use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{RediffError, error::RediffResult};

/// The `for-each-ref` format every branch listing shares: short name,
/// symbolic-ref target (empty for real branches), committer date.
const REF_FORMAT: &str = "%(refname:short)%09%(symref)%09%(committerdate:raw)";

/// The prefix every rediff worktree directory carries — the prune keys on it.
const WORKTREE_PREFIX: &str = "rediff-";

/// The remote the GitHub integration reads the origin URL from and
/// fetches pull requests from.
pub const GITHUB_REMOTE: &str = "origin";

/// The names [`default_branch_ref`] tries when the repository has no
/// answer of its own.
const DEFAULT_BRANCH_CANDIDATES: [&str; 6] =
    ["main", "master", "dev", "develop", "trunk", "default"];

fn git_output(repo: &Path, args: &[&str]) -> RediffResult<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|err| RediffError::Git(format!("failed to spawn git: {err}")))
}

fn git_bytes(repo: &Path, args: &[&str]) -> RediffResult<Vec<u8>> {
    let output = git_output(repo, args)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(RediffError::Git(format!(
            "`git {}` failed: {}",
            args.join(" "),
            stderr
        )));
    }
    Ok(output.stdout)
}

/// Trimmed stdout for the single-token answers; payloads (diffs, file
/// contents) ride `git_bytes` instead — trimming would eat their lines.
fn git(repo: &Path, args: &[&str]) -> RediffResult<String> {
    Ok(String::from_utf8_lossy(&git_bytes(repo, args)?)
        .trim()
        .to_owned())
}

fn git_quiet(repo: &Path, args: &[&str]) -> Option<String> {
    let output = git_output(repo, args).ok()?;
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        None
    }
}

/// Check `ref_` out detached; run it in a worktree you own — the user's
/// checkout is never moved.
pub fn detached_checkout(repo: &Path, ref_: &str) -> RediffResult<()> {
    git(repo, &["checkout", "--detach", ref_])?;
    Ok(())
}

/// The raw diff between `from_ref` and `to_ref`; with `from_ref` of
/// `None`, the staged index against `to_ref` (normally `HEAD`).
pub fn get_diff(repo: &Path, from_ref: Option<&str>, to_ref: &str) -> RediffResult<String> {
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
    args.extend(diff_refs(from_ref, to_ref));
    let raw_diff = git_bytes(repo, &args)?;
    Ok(String::from_utf8_lossy(&raw_diff).into_owned())
}

/// The text of `path` at `rev`, or `None` when it has none there.
#[must_use]
pub fn show_file(repo: &Path, rev: &str, path: &str) -> Option<String> {
    let bytes = git_bytes(repo, &["show", &format!("{rev}:{path}")]).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The files a diff touches, one per line.
pub fn diff_file_names(repo: &Path, from: Option<&str>, to: &str) -> RediffResult<Vec<String>> {
    let mut args = vec!["diff", "--name-only"];
    args.extend(diff_refs(from, to));
    let stdout = git(repo, &args)?;
    Ok(stdout
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// The ref arguments of a diff: the two commits, or `--cached` against
/// `to_ref` when there is no `from_ref` — staged changes only; unstaged
/// edits and untracked files stay invisible until `git add` puts them in
/// the index.
fn diff_refs<'a>(from: Option<&'a str>, to: &'a str) -> Vec<&'a str> {
    from.map_or_else(|| vec!["--cached", to], |from| vec![from, to])
}

/// The repository root of `dir`; failure doubles as the not-a-repo check.
pub fn repo_root(dir: &Path) -> RediffResult<PathBuf> {
    Ok(PathBuf::from(git(dir, &["rev-parse", "--show-toplevel"])?))
}

/// The URL `remote` is configured with, `None` when the repository
/// carries no such remote. Read-only: the URL decides whether the
/// GitHub integration applies at all.
#[must_use]
pub fn remote_url(repo: &Path, remote: &str) -> Option<String> {
    git_quiet(repo, &["remote", "get-url", remote]).filter(|url| !url.is_empty())
}

/// The committer identity the repository's git config carries — the
/// reviewer behind the comments rediff writes on their behalf.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitIdentity {
    /// `git config user.name` — `None` when unset.
    pub name: Option<String>,
    /// `git config user.email` — `None` when unset.
    pub email: Option<String>,
}

/// The committer identity of `repo`: `git config user.name` and
/// `user.email`.
///
/// Best-effort by contract — an unset key (or a git that fails) stands
/// as `None` rather than failing the read: the identity decorates the
/// reviewer's comments, it never gates them.
#[must_use]
pub fn user_identity(repo: &Path) -> GitIdentity {
    GitIdentity {
        name: git_quiet(repo, &["config", "user.name"]).filter(|name| !name.is_empty()),
        email: git_quiet(repo, &["config", "user.email"]).filter(|email| !email.is_empty()),
    }
}

/// The rediff-owned ref a GitHub pull request's head is fetched into.
///
/// Its own namespace under `refs/rediff`, never colliding with the
/// user's refs, stable across fetches — the watcher fingerprints it
/// without touching the network.
#[must_use]
pub fn pull_ref(number: u64) -> String {
    format!("refs/rediff/pr/{number}")
}

/// Fetch GitHub's head ref for pull request `number` from `remote`
/// into [`pull_ref`] — and answer with the commit it names.
///
/// GitHub mirrors every pull request's head into
/// `refs/pull/<number>/head` on the base repository, the fork's
/// commit included, so one fetch lands the head whether the PR comes
/// from a fork or not. The `+` forces the update: a force-pushed PR
/// moves its head backwards as readily as forwards.
pub fn fetch_pull_ref(repo: &Path, remote: &str, number: u64) -> RediffResult<String> {
    ensure_ref(remote)?;
    let refspec = format!("+refs/pull/{number}/head:{}", pull_ref(number));
    git(repo, &["fetch", remote, &refspec])?;
    resolve_ref(repo, &pull_ref(number))
}

/// Fetch `remote`'s `refs/heads/<branch>` into the checkout.
///
/// The branch's latest commits land, and the remote-tracking ref
/// `refs/remotes/<remote>/<branch>` moves with them (created when the
/// checkout has never carried the branch). The remedy a blocked
/// pull-request review offers: the base branch's unfetched commits
/// ride in, and the review re-runs on the fresh base.
pub fn fetch_branch(repo: &Path, remote: &str, branch: &str) -> RediffResult<()> {
    // The branch rides as a bare argument: a `-`-opening name would
    // be read as one of git's own options.
    ensure_ref(branch)?;
    git(repo, &["fetch", remote, branch])?;
    Ok(())
}

/// A `-`-opening name would be read as one of git's own options; refuse it.
fn ensure_ref(reference: &str) -> RediffResult<()> {
    if reference.starts_with('-') {
        return Err(RediffError::Git(format!(
            "the git reference `{reference}` must not start with `-`"
        )));
    }
    Ok(())
}

/// The commit the remote's `refs/heads/<branch>` names, `None` when
/// the remote carries no such branch.
///
/// Read-only — no ref of the checkout moves: the remote's tip is
/// weighed against the local one for the same branch to tell whether
/// the fetches have caught up with it, which is what a pull-request
/// review's base stands on.
pub fn remote_branch_tip(repo: &Path, remote: &str, branch: &str) -> RediffResult<Option<String>> {
    // The branch rides behind `refs/heads/`: it can never be read as
    // one of git's own options, however it is spelled.
    let refname = format!("refs/heads/{branch}");
    let output = git_output(repo, &["ls-remote", remote, &refname])?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(RediffError::Git(format!(
            "`git ls-remote {remote} {refname}` failed: {stderr}"
        )));
    }
    // One `<sha>\t<refname>` line per matching ref; the branch names
    // at most one. No line: the remote carries no such branch.
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .find_map(|line| line.split_once('\t'))
        .map(|(sha, _)| sha.trim().to_owned())
        .filter(|sha| !sha.is_empty()))
}

/// A reference as the commit it names. Resolve in the workspace the
/// caller means — `HEAD` differs between worktrees.
pub fn resolve_ref(repo: &Path, reference: &str) -> RediffResult<String> {
    ensure_ref(reference)?;
    git(repo, &["rev-parse", "--verify", reference])
}

/// Branches of `repo`: the local ones, or — with `remote` — the
/// remote-tracking ones that have no local twin.
pub fn list_branches(repo: &Path, remote: bool) -> RediffResult<Vec<String>> {
    let refs = list_refs(repo, if remote { "refs/remotes" } else { "refs/heads" })?;
    if !remote {
        return Ok(refs);
    }
    // A remote hides behind the local branch mirroring it: the picker
    // never shows the same branch twice.
    let local = list_refs(repo, "refs/heads")?;
    Ok(refs
        .into_iter()
        .filter(|name| !has_local_twin(name, &local))
        .collect())
}

fn has_local_twin(remote_name: &str, local: &[String]) -> bool {
    remote_name
        .split_once('/')
        .is_some_and(|(_, branch)| local.iter().any(|b| b == branch))
}

fn list_refs(repo: &Path, namespace: &str) -> RediffResult<Vec<String>> {
    let stdout = git(
        repo,
        &["for-each-ref", &format!("--format={REF_FORMAT}"), namespace],
    )?;
    let mut refs: Vec<(String, i64)> = stdout
        .lines()
        .filter_map(|line| {
            let (name, rest) = line.split_once('\t')?;
            let (symref, date) = rest.split_once('\t')?;
            let name = name.trim();
            // Symbolic refs (`origin/HEAD`) are pointers, not branches.
            if name.is_empty() || !symref.trim().is_empty() {
                return None;
            }
            let timestamp = date.split_whitespace().next().unwrap_or("0");
            Some((name.to_owned(), timestamp.parse().unwrap_or(0)))
        })
        .collect();
    refs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(refs.into_iter().map(|(name, _)| name).collect())
}

/// The checked-out branch, or `None` for a detached HEAD.
#[must_use]
pub fn current_branch(repo: &Path) -> Option<String> {
    git_quiet(repo, &["symbolic-ref", "--short", "HEAD"]).filter(|name| !name.is_empty())
}

/// A ref as a display name: `refs/heads/main` and `refs/remotes/origin/main`
/// both read as `main`.
#[must_use]
pub fn short_ref(reference: &str) -> &str {
    if let Some(name) = reference.strip_prefix("refs/heads/") {
        return name;
    }
    if let Some(rest) = reference.strip_prefix("refs/remotes/") {
        return rest.split_once('/').map_or(rest, |(_, branch)| branch);
    }
    reference
}

/// The default branch `D`: the repository's own answer (`origin/HEAD`)
/// first, then [`DEFAULT_BRANCH_CANDIDATES`], then
/// `git var GIT_DEFAULT_BRANCH`.
pub fn default_branch_ref(repo: &Path) -> RediffResult<String> {
    if let Some(target) = git_quiet(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--symbolic-full-name",
            "refs/remotes/origin/HEAD",
        ],
    )
    .filter(|target| !target.is_empty())
    {
        return Ok(target);
    }
    for name in DEFAULT_BRANCH_CANDIDATES {
        if let Some(found) = resolve_branch_ref(repo, name) {
            return Ok(found);
        }
    }
    let name = git(repo, &["var", "GIT_DEFAULT_BRANCH"])?;
    if name.is_empty() {
        return Err(RediffError::Git(
            "the repository has no resolvable default branch".to_owned(),
        ));
    }
    resolve_branch_ref(repo, &name).ok_or_else(|| {
        RediffError::Git(format!(
            "git reports the default branch as `{name}`, but it does not exist"
        ))
    })
}

/// A branch name as a ref that exists: local first, then `origin/`.
fn resolve_branch_ref(repo: &Path, name: &str) -> Option<String> {
    [
        format!("refs/heads/{name}"),
        format!("refs/remotes/origin/{name}"),
    ]
    .into_iter()
    .find(|candidate| git_quiet(repo, &["rev-parse", "--verify", "--quiet", candidate]).is_some())
}

/// The closest branching point: `git merge-base <branch> <default_ref>`.
pub fn merge_base(repo: &Path, branch: &str, default_ref: &str) -> RediffResult<String> {
    ensure_ref(branch)?;
    ensure_ref(default_ref)?;
    let x_ref = git(repo, &["rev-parse", "--symbolic-full-name", branch])?;
    let d_ref = git(repo, &["rev-parse", "--symbolic-full-name", default_ref])?;
    // X == D: git does not fail there (a commit is its own merge-base)
    // and the diff would be empty — refuse it here instead.
    if x_ref == d_ref {
        return Err(RediffError::Git(format!(
            "`{branch}` is the default branch — there is no diff against itself"
        )));
    }
    let sha = git(repo, &["merge-base", branch, default_ref])?;
    if sha.is_empty() {
        return Err(RediffError::Git(format!(
            "git merge-base found no branching point between `{branch}` and `{default_ref}`"
        )));
    }
    Ok(sha)
}

/// The staged state: how many files are in the index but not yet in
/// `HEAD`, and by how many lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkingTreeStats {
    pub files: usize,
    pub added: usize,
    pub deleted: usize,
}

/// The staged numstat: one `added \t deleted \t path` line per staged
/// file.
fn staged_numstat(repo: &Path) -> RediffResult<String> {
    git(
        repo,
        &[
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--find-renames",
            "--numstat",
            "HEAD",
        ],
    )
}

/// The staged state, `None` when the index matches `HEAD`. Binary files
/// report `-` and contribute nothing to the sums.
pub fn working_tree_stats(repo: &Path) -> RediffResult<Option<WorkingTreeStats>> {
    let numstat = staged_numstat(repo)?;
    if numstat.is_empty() {
        return Ok(None);
    }
    let mut added = 0;
    let mut deleted = 0;
    for line in numstat.lines() {
        // A numstat line is `added \t deleted \t path`.
        let mut counts = line.split('\t');
        let (Some(added_cell), Some(deleted_cell)) = (counts.next(), counts.next()) else {
            continue;
        };
        added += added_cell.parse().unwrap_or(0);
        deleted += deleted_cell.parse().unwrap_or(0);
    }
    Ok(Some(WorkingTreeStats {
        files: numstat.lines().count(),
        added,
        deleted,
    }))
}

/// The working tree's uncommitted leftovers: how many files
/// `git add -A` would stage.
///
/// Unstaged edits and deletions of tracked files included, untracked
/// files on top. Zero when every change sits in the index already:
/// the staged review reads exactly those, and the leftovers are what
/// keeps it from reading the rest.
pub fn unstaged_file_count(repo: &Path) -> RediffResult<usize> {
    // The raw bytes, never the trimmed single-token read: porcelain's
    // first column is a status character that may well be a space —
    // trimming would eat it and misread ` M` as a staged entry.
    let raw = git_bytes(repo, &["status", "--porcelain"])?;
    let stdout = String::from_utf8_lossy(&raw);
    Ok(stdout
        .lines()
        .filter(|line| is_unstaged_entry(line))
        .count())
}

/// Whether a `git status --porcelain` line is a leftover `git add -A`
/// would pick up.
///
/// The line reads `XY <path>`: X the index status, Y the worktree
/// status — `??` marks an untracked file, and any other non-blank
/// worktree-side status means the file moved after it was last
/// staged. A purely staged entry (`M `, `A `, `D ` over a blank Y) is
/// not: the index already carries it.
const fn is_unstaged_entry(line: &str) -> bool {
    match line.as_bytes() {
        [index, worktree, ..] => *index == b'?' || *worktree != b' ',
        _ => false,
    }
}

/// Stage every uncommitted change into the index: `git add -A`, from
/// the app itself.
///
/// Tracked edits and deletions alike, untracked files included. The
/// picker's stage-all strip fires it while leftovers stand outside
/// the index.
pub fn stage_all(repo: &Path) -> RediffResult<()> {
    git(repo, &["add", "-A"])?;
    Ok(())
}

/// The commit SHA a ref names, or `None` when it does not exist.
pub fn rev_parse_commit(repo: &Path, reference: &str) -> RediffResult<Option<String>> {
    ensure_ref(reference)?;
    let output = git_output(repo, &["rev-parse", "--verify", "--quiet", reference])?;
    match output.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        )),
        // `--quiet`: a missing ref exits 1 without a word.
        Some(1) => Ok(None),
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            Err(RediffError::Git(if stderr.is_empty() {
                format!("git rev-parse {reference} failed")
            } else {
                stderr
            }))
        }
    }
}

/// A digest over HEAD and the staged numstat — the watcher's signal that
/// the index moved. The leftovers outside it ride the watcher's count,
/// not this digest: they are news of a different kind.
pub fn working_tree_fingerprint(repo: &Path) -> RediffResult<String> {
    let head = git(repo, &["rev-parse", "HEAD"])?;
    let numstat = staged_numstat(repo)?;
    Ok(digest(&[head.as_str(), numstat.as_str()]))
}

/// A hex SHA-256 over length-prefixed parts: compared for equality only.
fn digest(parts: &[&str]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hasher
        .finalize()
        .iter()
        .fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// Materialize `rev` in a fresh detached worktree under the temp
/// directory. The caller owns removal ([`worktree_remove`]).
pub fn worktree_add_detached(repo: &Path, rev: &str) -> RediffResult<PathBuf> {
    ensure_ref(rev)?;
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
                // though it did not a moment ago.
                if path.exists() {
                    continue;
                }
                return Err(err);
            }
        }
    }
    Err(RediffError::Git(
        "could not find a free temporary worktree path".to_owned(),
    ))
}

fn candidate_worktree_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or_default(|since| since.as_nanos());
    std::env::temp_dir().join(format!("{WORKTREE_PREFIX}{}-{nanos:x}", std::process::id()))
}

/// Remove a worktree: its directory and its administrative entry.
/// `--force` because the run may have left writes inside — rediff owns
/// the directory outright.
pub fn worktree_remove(repo: &Path, path: &Path) -> RediffResult<()> {
    let path_str = path.to_string_lossy().into_owned();
    git(repo, &["worktree", "remove", "--force", &path_str]).map(|_| ())
}

/// The worktree paths registered for `repo`, main workspace first.
pub fn worktree_list(repo: &Path) -> RediffResult<Vec<PathBuf>> {
    let stdout = git(repo, &["worktree", "list", "--porcelain"])?;
    Ok(stdout
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .collect())
}

/// Remove every stale rediff worktree of `repo` — leftovers of sessions
/// that ended badly — then prune the entries whose directories are gone.
/// Assumes one rediff process at a time.
pub fn prune_temp_worktrees(repo: &Path) -> RediffResult<()> {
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
        // The directory may already be gone: the prune below drops the
        // administrative entry instead.
        if let Err(err) = worktree_remove(repo, path) {
            tracing::debug!(
                "stale worktree `{}` could not be removed: {err}",
                path.display()
            );
        }
    }
    git(repo, &["worktree", "prune"]).map(|_| ())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Every fixture git invocation isolates the machine's gitconfig and
    /// sets a fixed identity: host settings must never leak into a test repo.
    fn git_cmd(dir: &Path, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "rediff")
            .env("GIT_AUTHOR_EMAIL", "rediff@example.com")
            .env("GIT_COMMITTER_NAME", "rediff")
            .env("GIT_COMMITTER_EMAIL", "rediff@example.com")
            .output()
            .expect("git runs")
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let output = git_cmd(dir, args);
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        dir
    }

    fn commit(dir: &Path, files: &[(&str, &str)], message: &str) -> String {
        for (name, contents) in files {
            std::fs::write(dir.join(name), contents).unwrap();
        }
        run_git(dir, &["add", "-A"]);
        run_git(dir, &["commit", "-qm", message]);
        head(dir)
    }

    fn head(dir: &Path) -> String {
        String::from_utf8(git_cmd(dir, &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_owned()
    }

    /// A throwaway repository with a `feature` branch off `main`.
    fn repo_with_branches() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path();
        run_git(repo, &["init", "--initial-branch=main", "."]);
        run_git(repo, &["commit", "--allow-empty", "-m", "initial"]);
        run_git(repo, &["branch", "feature"]);
        dir
    }

    fn raw_checkout(repo: &Path, branch: &str) {
        run_git(repo, &["checkout", "-q", branch]);
    }

    /// An empty commit at a fixed committer date — the date-sorted listing
    /// needs control over the clock.
    fn commit_at(repo: &Path, date: &str, message: &str) {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["commit", "--allow-empty", "-m", message])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "rediff")
            .env("GIT_AUTHOR_EMAIL", "rediff@example.com")
            .env("GIT_COMMITTER_NAME", "rediff")
            .env("GIT_COMMITTER_EMAIL", "rediff@example.com")
            .env("GIT_COMMITTER_DATE", date)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn get_diff_reports_changes_between_two_commits() {
        let dir = init_repo();
        let first = commit(dir.path(), &[("f.txt", "a\nb\n")], "first");
        let second = commit(dir.path(), &[("f.txt", "a\nCHANGED\n")], "second");

        let diff = get_diff(dir.path(), Some(&first), &second).unwrap();
        assert!(diff.contains("diff --git a/f.txt b/f.txt"), "{diff}");
        assert!(
            diff.contains("-b\n") && diff.contains("+CHANGED\n"),
            "{diff}"
        );
        // A ref-vs-ref diff is read-only.
        assert_eq!(head(dir.path()), second);
    }

    #[test]
    fn get_diff_detects_renames() {
        let dir = init_repo();
        let first = commit(dir.path(), &[("old.txt", "keep\n-old\n")], "first");
        std::fs::rename(dir.path().join("old.txt"), dir.path().join("new.txt")).unwrap();
        std::fs::write(dir.path().join("new.txt"), "keep\n+new\n").unwrap();
        run_git(dir.path(), &["add", "-A"]);
        run_git(dir.path(), &["commit", "-qm", "rename"]);
        let second = head(dir.path());

        let diff = get_diff(dir.path(), Some(&first), &second).unwrap();
        assert!(diff.contains("rename from old.txt"), "{diff}");
        assert!(diff.contains("rename to new.txt"), "{diff}");
    }

    #[test]
    fn get_diff_is_empty_for_identical_refs() {
        let dir = init_repo();
        let head = commit(dir.path(), &[("f.txt", "a\n")], "only");
        assert_eq!(get_diff(dir.path(), Some(&head), &head).unwrap(), "");
    }

    #[test]
    fn get_diff_rejects_unknown_refs() {
        let dir = init_repo();
        let head = commit(dir.path(), &[("f.txt", "a\n")], "only");
        let err = get_diff(dir.path(), Some("no-such-ref"), &head).unwrap_err();
        assert!(err.to_string().contains("no-such-ref"), "{err}");
        let err = get_diff(dir.path(), Some(&head), "no-such-ref").unwrap_err();
        assert!(err.to_string().contains("no-such-ref"), "{err}");
    }

    #[test]
    fn show_file_returns_the_blob_at_a_ref_or_none() {
        let dir = init_repo();
        let first = commit(
            dir.path(),
            &[("f.txt", "old\n"), ("gone.txt", "bye\n")],
            "first",
        );
        std::fs::remove_file(dir.path().join("gone.txt")).unwrap();
        let second = commit(dir.path(), &[("f.txt", "new\n")], "second");
        assert_eq!(
            show_file(dir.path(), &first, "f.txt").as_deref(),
            Some("old\n")
        );
        assert_eq!(
            show_file(dir.path(), &second, "f.txt").as_deref(),
            Some("new\n")
        );
        // A created file's old side, and a deleted file at the new ref.
        assert_eq!(show_file(dir.path(), &second, "gone.txt"), None);
        assert_eq!(show_file(dir.path(), &first, "created.txt"), None);
    }

    #[test]
    fn get_diff_rejects_a_non_repository() {
        let dir = tempfile::tempdir().unwrap();
        assert!(get_diff(dir.path(), Some("HEAD"), "HEAD").is_err());
    }

    #[test]
    fn get_diff_without_from_ref_shows_staged_changes_only() {
        let dir = init_repo();
        let repo = dir.path();
        std::fs::write(repo.join("modified.txt"), "before\n").unwrap();
        std::fs::write(repo.join("deleted.txt"), "gone\n").unwrap();
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "base"]);

        // Unstaged edit, unstaged deletion, untracked file: none of
        // these is in the index.
        std::fs::write(repo.join("modified.txt"), "after\n").unwrap();
        std::fs::remove_file(repo.join("deleted.txt")).unwrap();
        std::fs::write(repo.join("untracked.txt"), "fresh\n").unwrap();
        assert_eq!(get_diff(repo, None, "HEAD").unwrap(), "");

        run_git(repo, &["add", "modified.txt"]);
        run_git(repo, &["rm", "-q", "deleted.txt"]);
        run_git(repo, &["add", "untracked.txt"]);

        let diff = get_diff(repo, None, "HEAD").unwrap();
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
        assert_eq!(head(repo), git(repo, &["rev-parse", "main"]).unwrap());
    }

    #[test]
    fn get_diff_without_from_ref_is_empty_for_a_clean_tree() {
        let dir = init_repo();
        let _ = commit(dir.path(), &[("f.txt", "a\n")], "only");
        assert_eq!(get_diff(dir.path(), None, "HEAD").unwrap(), "");
    }

    #[test]
    fn diff_file_names_lists_the_changed_files_either_way() {
        let dir = init_repo();
        let repo = dir.path();
        let first = commit(repo, &[("f.txt", "a\n"), ("g.txt", "b\n")], "first");
        commit(
            repo,
            &[("f.txt", "changed\n"), ("h.txt", "new\n")],
            "second",
        );
        let second = head(repo);

        assert_eq!(
            diff_file_names(repo, Some(&first), &second).expect("names"),
            vec!["f.txt".to_owned(), "h.txt".to_owned()]
        );
        // Nothing staged against HEAD: no names.
        assert_eq!(
            diff_file_names(repo, None, "HEAD").expect("names"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn repo_root_resolves_the_top_level() {
        let dir = init_repo();
        let nested = dir.path().join("crates").join("inner");
        std::fs::create_dir_all(&nested).expect("mkdir");

        // Canonicalized on both sides: a symlinked temp directory must
        // not skew the comparison.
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
    fn resolve_ref_resolves_refs_and_reports_unknown_ones() {
        let dir = repo_with_branches();
        let repo = dir.path();

        let resolved = resolve_ref(repo, "feature").expect("resolves");
        assert_eq!(resolved.len(), 40, "a sha1: {resolved}");
        assert_eq!(Some(resolved), git(repo, &["rev-parse", "feature"]).ok());
        // HEAD resolves — in the workspace being resolved in.
        assert_eq!(resolve_ref(repo, "HEAD").expect("head"), head(repo));
        // A missing ref fails with git's own wording; a `-`-opening name
        // is refused before the run.
        assert!(resolve_ref(repo, "no-such-ref").is_err());
        assert!(resolve_ref(repo, "-feature").is_err());
    }

    #[test]
    fn branches_sort_by_commit_date_with_name_as_tie_break() {
        let dir = repo_with_branches();
        let repo = dir.path();
        // Both branches sit on the initial commit — equal dates — so the
        // name tie-break decides.
        assert_eq!(
            list_branches(repo, false).expect("list"),
            vec!["feature".to_owned(), "main".to_owned()]
        );

        raw_checkout(repo, "main");
        commit_at(repo, "2099-01-01T00:00:00", "main moves");
        assert_eq!(
            list_branches(repo, false).expect("list"),
            vec!["main".to_owned(), "feature".to_owned()]
        );
    }

    #[test]
    fn remote_branches_hide_local_twins_and_skip_symbolic_refs() {
        let origin = tempfile::tempdir().expect("tempdir");
        let origin_repo = origin.path();
        run_git(origin_repo, &["init", "--initial-branch=main", "."]);
        std::fs::write(origin_repo.join("a.txt"), "a\n").expect("write");
        run_git(origin_repo, &["add", "-A"]);
        commit_at(origin_repo, "2024-01-01T00:00:00", "origin main");
        run_git(origin_repo, &["checkout", "-qb", "hotfix"]);
        std::fs::write(origin_repo.join("h.txt"), "h\n").expect("write");
        run_git(origin_repo, &["add", "-A"]);
        commit_at(origin_repo, "2024-03-01T00:00:00", "origin hotfix");
        run_git(origin_repo, &["checkout", "-qb", "topic"]);
        std::fs::write(origin_repo.join("t.txt"), "t\n").expect("write");
        run_git(origin_repo, &["add", "-A"]);
        commit_at(origin_repo, "2024-06-01T00:00:00", "origin topic");

        // A fresh clone checks out the origin's HEAD (`topic`) and
        // carries the remote refs, including the `origin/HEAD` pointer.
        let work = tempfile::tempdir().expect("tempdir");
        run_git(
            work.path(),
            &["clone", "-q", origin_repo.to_str().expect("utf8 path"), "."],
        );

        // `origin/topic` hides behind the local `topic`; `origin/HEAD`
        // is a pointer, not a branch. What remains is date-sorted.
        assert_eq!(
            list_branches(work.path(), true).expect("list"),
            vec!["origin/hotfix".to_owned(), "origin/main".to_owned()]
        );
        assert_eq!(
            list_branches(work.path(), false).expect("list"),
            vec!["topic".to_owned()]
        );
    }

    #[test]
    fn remote_branches_are_empty_without_remotes() {
        let dir = repo_with_branches();
        assert_eq!(
            list_branches(dir.path(), true).expect("list"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn short_ref_strips_its_prefixes() {
        assert_eq!(short_ref("refs/heads/main"), "main");
        assert_eq!(short_ref("refs/remotes/origin/main"), "main");
        // Any remote, and a nested branch name keeps its shape past it.
        assert_eq!(short_ref("refs/remotes/upstream/main"), "main");
        assert_eq!(short_ref("refs/remotes/origin/feature/x"), "feature/x");
        assert_eq!(short_ref("HEAD"), "HEAD");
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
    fn default_branch_trusts_origin_head_over_the_guess() {
        // An origin whose default branch is not one the heuristic knows.
        let origin = tempfile::tempdir().expect("tempdir");
        run_git(
            origin.path(),
            &["init", "-q", "--initial-branch=release", "."],
        );
        std::fs::write(origin.path().join("base.txt"), "b\n").expect("write");
        run_git(origin.path(), &["add", "-A"]);
        run_git(origin.path(), &["commit", "-qm", "origin base"]);

        // The clone carries `origin/HEAD` pointing at the remote's
        // default — the repository's own answer outranks the heuristic.
        let work = tempfile::tempdir().expect("tempdir");
        run_git(
            work.path(),
            &[
                "clone",
                "-q",
                origin.path().to_str().expect("utf8 path"),
                ".",
            ],
        );
        assert_eq!(
            default_branch_ref(work.path()).expect("default"),
            "refs/remotes/origin/release"
        );
    }

    #[test]
    fn references_opening_with_a_dash_are_refused() {
        let dir = repo_with_branches();
        let repo = dir.path();
        assert!(rev_parse_commit(repo, "-main").is_err());
        assert!(merge_base(repo, "-feature", "refs/heads/main").is_err());
        assert!(worktree_add_detached(repo, "-feature").is_err());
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
    fn working_tree_stats_is_none_when_clean_and_counts_staged_only() {
        let dir = repo_with_branches();
        let repo = dir.path();
        assert_eq!(working_tree_stats(repo).expect("stats"), None);

        std::fs::write(repo.join("tracked.txt"), "x\n").expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "tracked baseline"]);
        std::fs::write(repo.join("tracked.txt"), "y\nz\nw\n").expect("write");
        std::fs::write(repo.join("untracked.txt"), "loose\n").expect("write");
        // Neither the unstaged edit nor the untracked file is in the
        // index: the staged state is still clean.
        assert_eq!(working_tree_stats(repo).expect("stats"), None);

        run_git(repo, &["add", "tracked.txt"]);
        assert_eq!(
            working_tree_stats(repo).expect("stats"),
            Some(WorkingTreeStats {
                files: 1,
                added: 3,
                deleted: 1,
            })
        );
    }

    #[test]
    fn working_tree_stats_skip_binary_line_counts() {
        let dir = repo_with_branches();
        let repo = dir.path();
        std::fs::write(repo.join("bin.dat"), [0u8, 1, 2]).expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "binary"]);
        // Grow the binary past git's first-bytes heuristic and stage it.
        std::fs::write(repo.join("bin.dat"), [0u8, 1, 2, 0, 3]).expect("write");
        run_git(repo, &["add", "bin.dat"]);

        // numstat reports `-` for binary rows: the file counts, the line
        // sums stay at zero.
        assert_eq!(
            working_tree_stats(repo).expect("stats"),
            Some(WorkingTreeStats {
                files: 1,
                added: 0,
                deleted: 0,
            })
        );
    }

    #[test]
    fn the_unstaged_count_reads_whats_left_out_of_the_index() {
        let dir = repo_with_branches();
        let repo = dir.path();
        std::fs::write(repo.join("tracked.txt"), "base\n").expect("write");
        std::fs::write(repo.join("doomed.txt"), "bye\n").expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "base"]);

        // A clean tree: nothing left outside the index.
        assert_eq!(unstaged_file_count(repo).expect("count"), 0);

        // An unstaged edit, an unstaged deletion, and an untracked
        // file: three leftovers — the tree moved, the index did not.
        std::fs::write(repo.join("tracked.txt"), "changed\n").expect("write");
        std::fs::remove_file(repo.join("doomed.txt")).expect("remove");
        std::fs::write(repo.join("loose.txt"), "fresh\n").expect("write");
        assert_eq!(unstaged_file_count(repo).expect("count"), 3);

        // Staging the tracked edit leaves the other two.
        run_git(repo, &["add", "tracked.txt"]);
        assert_eq!(unstaged_file_count(repo).expect("count"), 2);
        // …and staging everything empties the leftovers.
        run_git(repo, &["add", "-A"]);
        assert_eq!(unstaged_file_count(repo).expect("count"), 0);
    }

    #[test]
    fn a_purely_staged_entry_is_no_leftover() {
        let dir = repo_with_branches();
        let repo = dir.path();
        std::fs::write(repo.join("tracked.txt"), "base\n").expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "base"]);

        // A new file, a modification, and a deletion — all staged:
        // the index carries every change and the tree matches it.
        std::fs::write(repo.join("added.txt"), "new\n").expect("write");
        std::fs::write(repo.join("tracked.txt"), "changed\n").expect("write");
        std::fs::remove_file(repo.join("tracked.txt")).expect("remove");
        run_git(repo, &["add", "-A"]);
        assert_eq!(unstaged_file_count(repo).expect("count"), 0);
        // The staged stats carry all three changes regardless.
        assert_eq!(
            working_tree_stats(repo).expect("stats"),
            Some(WorkingTreeStats {
                files: 2,
                added: 1,
                deleted: 1,
            })
        );
    }

    #[test]
    fn stage_all_stages_every_leftover() {
        let dir = repo_with_branches();
        let repo = dir.path();
        std::fs::write(repo.join("tracked.txt"), "base\n").expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "base"]);

        // An unstaged edit and an untracked file.
        std::fs::write(repo.join("tracked.txt"), "changed\n").expect("write");
        std::fs::write(repo.join("loose.txt"), "fresh\n").expect("write");
        assert_eq!(unstaged_file_count(repo).expect("count"), 2);

        stage_all(repo).expect("stage");

        // Everything landed in the index: no leftovers, and the
        // staged stats now carry both files — the edit as the one
        // line it replaces, the untracked file as its addition.
        assert_eq!(unstaged_file_count(repo).expect("count"), 0);
        assert_eq!(
            working_tree_stats(repo).expect("stats"),
            Some(WorkingTreeStats {
                files: 2,
                added: 2,
                deleted: 1,
            })
        );
    }

    #[test]
    fn the_identity_reads_the_repository_config() {
        // The read is the merged config by design — the reviewer's
        // identity usually stands in the global gitconfig — so the
        // fixture pins the local overrides, which win over whatever the
        // host carries.
        let dir = init_repo();
        let repo = dir.path();
        run_git(repo, &["config", "user.name", "Serhiy S."]);
        run_git(repo, &["config", "user.email", "serhiy@example.com"]);
        assert_eq!(
            user_identity(repo),
            GitIdentity {
                name: Some("Serhiy S.".to_owned()),
                email: Some("serhiy@example.com".to_owned()),
            }
        );
        // A blank name reads as none all the same — the local blank
        // overrides whatever the host's global config carries.
        run_git(repo, &["config", "user.name", "  "]);
        assert_eq!(user_identity(repo).name, None);
    }

    #[test]
    fn rev_parse_commit_resolves_refs_and_reports_missing_ones() {
        let dir = repo_with_branches();
        let repo = dir.path();
        let sha = rev_parse_commit(repo, "main")
            .expect("git runs")
            .expect("main exists");
        assert_eq!(sha.len(), 40, "a sha1: {sha}");
        assert_eq!(Some(sha), git(repo, &["rev-parse", "main"]).ok());
        // A branch that never existed: `None`, not an error.
        assert_eq!(
            rev_parse_commit(repo, "no-such-branch").expect("git runs"),
            None
        );
        run_git(repo, &["branch", "-D", "feature"]);
        assert_eq!(rev_parse_commit(repo, "feature").expect("git runs"), None);
    }

    #[test]
    fn the_working_tree_fingerprint_moves_with_the_repository() {
        let dir = repo_with_branches();
        let repo = dir.path();
        let stable = working_tree_fingerprint(repo).expect("fingerprint");
        // The same state hashes the same.
        assert_eq!(working_tree_fingerprint(repo).expect("fingerprint"), stable);
        // An unstaged untracked file does not move it — the digest reads
        // the index, and the leftovers outside it are the watcher's
        // count's news, not this digest's.
        std::fs::write(repo.join("loose.txt"), "wip\n").expect("write");
        assert_eq!(working_tree_fingerprint(repo).expect("fingerprint"), stable);
        // Staging it does…
        run_git(repo, &["add", "loose.txt"]);
        let dirty = working_tree_fingerprint(repo).expect("fingerprint");
        assert_ne!(dirty, stable);
        // …and so does committing it (HEAD moves, the index empties).
        run_git(repo, &["commit", "-qm", "loose work"]);
        let committed = working_tree_fingerprint(repo).expect("fingerprint");
        assert_ne!(committed, dirty);
        // A further staged edit that changes the line counts moves it too.
        std::fs::write(repo.join("loose.txt"), "wip\nmore\n").expect("write");
        run_git(repo, &["add", "loose.txt"]);
        assert_ne!(
            working_tree_fingerprint(repo).expect("fingerprint"),
            committed
        );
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
            "mine\n"
        );
        // A fresh checkout materializes tracked files only.
        assert!(!wt.join("untracked.txt").exists());
        assert!(!wt.join("ignored.txt").exists());
        // No branch was created — `refs/heads` is untouched.
        assert_eq!(
            list_branches(repo, false).expect("list"),
            vec!["feature".to_owned(), "main".to_owned()]
        );

        worktree_remove(repo, &wt).expect("remove");
        assert!(!wt.exists());
        assert_eq!(worktree_list(repo).expect("list").len(), 1);
    }

    #[test]
    fn a_worktree_materializes_its_rev_and_leaves_the_checkout_alone() {
        let dir = init_repo();
        let repo = dir.path();
        commit(repo, &[("f.txt", "a\n")], "base");
        run_git(repo, &["switch", "-qc", "feature"]);
        commit(repo, &[("g.txt", "feature\n")], "feature");
        // `feature` stays checked out in the main workspace — `--detach`
        // must still materialize it.
        let tip = commit(repo, &[("h.txt", "feature again\n")], "feature tip");

        let worktree = worktree_add_detached(repo, "feature").expect("worktree");

        assert_eq!(
            std::fs::read_to_string(worktree.join("h.txt")).expect("read"),
            "feature again\n"
        );
        assert!(worktree.join("g.txt").try_exists().expect("exists"));
        // The main workspace is untouched: still on `feature` at the tip.
        assert_eq!(head(repo), tip);

        worktree_remove(repo, &worktree).expect("remove");
        assert!(!worktree.exists());
        assert_eq!(worktree_list(repo).expect("list").len(), 1);
    }

    #[test]
    fn detach_works_when_the_branch_is_the_current_checkout() {
        let dir = repo_with_branches();
        let repo = dir.path();
        // A plain `git worktree add <path> feature` would be refused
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

        // One abandoned with its directory still on disk…
        let abandoned = worktree_add_detached(repo, "feature").expect("add");
        // …and one whose directory is already gone.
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

    /// A clone carrying a GitHub-style pull ref: the origin holds
    /// `refs/pull/1/head` at the tip of its `feature` branch — the
    /// shape GitHub mirrors every pull request's head into. Returns
    /// the origin, the clone, and the tip the pull ref names.
    fn repo_with_pull_ref() -> (tempfile::TempDir, tempfile::TempDir, String) {
        let origin = tempfile::tempdir().expect("tempdir");
        let origin_repo = origin.path();
        run_git(origin_repo, &["init", "-q", "-b", "main"]);
        std::fs::write(origin_repo.join("base.txt"), "base\n").expect("write");
        run_git(origin_repo, &["add", "-A"]);
        run_git(origin_repo, &["commit", "-qm", "base"]);
        run_git(origin_repo, &["checkout", "-qb", "feature"]);
        std::fs::write(origin_repo.join("feature.txt"), "feature\n").expect("write");
        run_git(origin_repo, &["add", "-A"]);
        run_git(origin_repo, &["commit", "-qm", "feature work"]);
        let tip = head(origin_repo);
        run_git(origin_repo, &["update-ref", "refs/pull/1/head", &tip]);
        // Back on `main`: the clone follows the origin's HEAD, and the
        // test reads the clone's checkout as `main`.
        run_git(origin_repo, &["checkout", "-q", "main"]);

        let work = tempfile::tempdir().expect("tempdir");
        run_git(
            work.path(),
            &["clone", "-q", origin_repo.to_str().expect("utf8 path"), "."],
        );
        (origin, work, tip)
    }

    #[test]
    fn a_pull_ref_fetches_the_heads_commit_into_its_own_ref() {
        let (origin, work, tip) = repo_with_pull_ref();
        let repo = work.path();

        let sha = fetch_pull_ref(repo, "origin", 1).expect("the fetch");
        assert_eq!(sha, tip);
        // The commit stands in rediff's own ref; the user's refs —
        // the clone's branches, its HEAD — stand untouched.
        assert_eq!(
            rev_parse_commit(repo, &pull_ref(1))
                .expect("git runs")
                .as_deref(),
            Some(tip.as_str())
        );
        assert_eq!(current_branch(repo).as_deref(), Some("main"));
        assert_eq!(head(repo), git(repo, &["rev-parse", "main"]).unwrap());
        // The origin's URL reads back for the GitHub check.
        assert_eq!(
            remote_url(repo, "origin").as_deref(),
            Some(origin.path().to_str().expect("utf8 path"))
        );
    }

    #[test]
    fn a_force_pushed_pull_ref_moves_the_fetched_commit() {
        let (origin, work, _tip) = repo_with_pull_ref();
        let repo = work.path();
        fetch_pull_ref(repo, "origin", 1).expect("the first fetch");

        // The PR is force-pushed: the branch rewinds and a different
        // commit takes its place — the pull ref cannot fast-forward
        // onto it, the fetch has to force.
        run_git(origin.path(), &["checkout", "-q", "feature"]);
        run_git(origin.path(), &["reset", "-q", "--hard", "HEAD~1"]);
        std::fs::write(origin.path().join("rewritten.txt"), "rewritten\n").expect("write");
        run_git(origin.path(), &["add", "-A"]);
        run_git(origin.path(), &["commit", "-qm", "rewritten"]);
        let rewritten = head(origin.path());
        run_git(
            origin.path(),
            &["update-ref", "refs/pull/1/head", &rewritten],
        );

        let sha = fetch_pull_ref(repo, "origin", 1).expect("the re-fetch");
        assert_eq!(sha, rewritten);
    }

    #[test]
    fn fetching_a_pull_request_that_has_no_head_ref_fails() {
        let (_origin, work, _tip) = repo_with_pull_ref();
        let err = fetch_pull_ref(work.path(), "origin", 99).expect_err("no such PR");
        assert!(err.to_string().contains("refs/pull/99/head"), "{err}");
    }

    #[test]
    fn the_pull_ref_namespaces_under_rediff() {
        assert_eq!(pull_ref(12), "refs/rediff/pr/12");
    }

    #[test]
    fn a_missing_remote_has_no_url() {
        let dir = repo_with_branches();
        assert_eq!(remote_url(dir.path(), "origin"), None);
    }

    /// A clone of an origin carrying `main` and `topic`: the tip
    /// queries read the remote through it. Both directories must
    /// outlive the test's run — the clone talks to the origin.
    fn repo_with_remote_branches() -> (tempfile::TempDir, tempfile::TempDir) {
        let origin = tempfile::tempdir().expect("tempdir");
        let origin_repo = origin.path();
        run_git(origin_repo, &["init", "-q", "-b", "main"]);
        std::fs::write(origin_repo.join("a.txt"), "a\n").expect("write");
        run_git(origin_repo, &["add", "-A"]);
        run_git(origin_repo, &["commit", "-qm", "base"]);
        run_git(origin_repo, &["checkout", "-qb", "topic"]);
        std::fs::write(origin_repo.join("t.txt"), "t\n").expect("write");
        run_git(origin_repo, &["add", "-A"]);
        run_git(origin_repo, &["commit", "-qm", "topic"]);
        run_git(origin_repo, &["checkout", "-q", "main"]);

        let work = tempfile::tempdir().expect("tempdir");
        run_git(
            work.path(),
            &["clone", "-q", origin_repo.to_str().expect("utf8 path"), "."],
        );
        (origin, work)
    }

    #[test]
    fn the_remote_branch_tip_names_the_remotes_own_tip() {
        let (origin, work) = repo_with_remote_branches();
        let repo = work.path();
        // Both branches read through the remote, exactly as the
        // remote carries them — the clone's own tracking refs name
        // the same commits.
        assert_eq!(
            remote_branch_tip(repo, "origin", "main").expect("tip"),
            Some(git(repo, &["rev-parse", "origin/main"]).unwrap())
        );
        assert_eq!(
            remote_branch_tip(repo, "origin", "topic").expect("tip"),
            Some(git(repo, &["rev-parse", "origin/topic"]).unwrap())
        );
        // …a branch the remote does not carry names nothing.
        assert_eq!(
            remote_branch_tip(repo, "origin", "no-such-branch").expect("tip"),
            None
        );

        // The remote's `main` moves ahead: the tip follows the
        // remote, not the clone's own `origin/main` — which is
        // exactly the gap a pull-request review must not miss.
        std::fs::write(origin.path().join("a.txt"), "moved\n").expect("write");
        run_git(origin.path(), &["add", "-A"]);
        run_git(origin.path(), &["commit", "-qm", "main moves"]);
        let remote_tip = remote_branch_tip(repo, "origin", "main")
            .expect("tip")
            .expect("the branch stands");
        assert_ne!(
            Some(remote_tip.clone()),
            git(repo, &["rev-parse", "origin/main"]).ok(),
            "the clone's tracking ref has not followed"
        );
        assert_eq!(
            Some(remote_tip),
            git(origin.path(), &["rev-parse", "main"]).ok()
        );
    }

    #[test]
    fn fetching_a_branch_lands_its_commits_and_moves_the_tracking_ref() {
        let (origin, work) = repo_with_remote_branches();
        let repo = work.path();
        // The origin's `main` moves ahead; the clone's tracking ref
        // stays where the clone left it…
        std::fs::write(origin.path().join("a.txt"), "moved\n").expect("write");
        run_git(origin.path(), &["add", "-A"]);
        run_git(origin.path(), &["commit", "-qm", "main moves"]);
        let stale = git(repo, &["rev-parse", "origin/main"]).unwrap();
        assert_ne!(
            git(origin.path(), &["rev-parse", "main"]).unwrap(),
            stale,
            "the remote really moved"
        );

        // …until the fetch lands it: the tracking ref rides the
        // branch, and the checkout stands untouched.
        fetch_branch(repo, "origin", "main").expect("the fetch");
        assert_eq!(
            git(repo, &["rev-parse", "origin/main"]).unwrap(),
            git(origin.path(), &["rev-parse", "main"]).unwrap()
        );
        assert_eq!(current_branch(repo).as_deref(), Some("main"));
    }

    #[test]
    fn fetching_a_branch_the_clone_never_carried_creates_its_tracking_ref() {
        let (origin, work) = repo_with_remote_branches();
        let repo = work.path();
        // A branch the origin grows after the clone: nothing in the
        // checkout tracks it yet.
        run_git(origin.path(), &["checkout", "-qb", "late"]);
        std::fs::write(origin.path().join("late.txt"), "late\n").expect("write");
        run_git(origin.path(), &["add", "-A"]);
        run_git(origin.path(), &["commit", "-qm", "late branch"]);
        assert!(
            rev_parse_commit(repo, "refs/remotes/origin/late")
                .expect("git runs")
                .is_none()
        );

        // The fetch creates the tracking ref — the blocked review's
        // base-branch fetch lands branches the checkout never saw.
        fetch_branch(repo, "origin", "late").expect("the fetch");
        assert_eq!(
            rev_parse_commit(repo, "refs/remotes/origin/late")
                .expect("git runs")
                .as_deref(),
            Some(git(origin.path(), &["rev-parse", "late"]).unwrap().as_str())
        );
    }

    #[test]
    fn fetching_a_dash_opening_branch_is_refused() {
        let dir = repo_with_branches();
        assert!(fetch_branch(dir.path(), "origin", "-main").is_err());
    }

    #[test]
    fn an_unreachable_remote_fails_the_tip_query() {
        let dir = repo_with_branches();
        let ghost = tempfile::tempdir().expect("tempdir");
        let not_a_repo = ghost.path().join("no-repo-here");
        run_git(
            dir.path(),
            &[
                "remote",
                "add",
                "origin",
                not_a_repo.to_str().expect("utf8 path"),
            ],
        );
        let err = remote_branch_tip(dir.path(), "origin", "main").expect_err("no remote");
        assert!(err.to_string().contains("ls-remote"), "{err}");
    }
}
