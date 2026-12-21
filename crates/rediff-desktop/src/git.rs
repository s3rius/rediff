//! Git operations the app owns — all via shelling out to the `git`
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

/// Run git in `repo`: the one spawn every call rides — argument order and
/// working directory never drift between the helpers built on it.
fn git_output(repo: &std::path::Path, args: &[&str]) -> Result<std::process::Output, GitError> {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|err| GitError::new(format!("cannot run git: {err}")))
}

/// Run git in `repo`, returning trimmed stdout on success. Failure carries
/// git's stderr (or the spawn error) into the message.
fn git(repo: &std::path::Path, args: &[&str]) -> Result<String, GitError> {
    let output = git_output(repo, args)?;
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
    let output = git_output(repo, args).ok()?;
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        None
    }
}

/// The repository root of `dir`: `git rev-parse --show-toplevel`.
/// Failure doubles as the "is this a git repository?" check.
pub fn repo_root(dir: &std::path::Path) -> Result<std::path::PathBuf, GitError> {
    Ok(std::path::PathBuf::from(git(dir, &["rev-parse", "--show-toplevel"])?.trim()))
}

/// The files a diff touches, one per line: `git diff --name-only`
/// between two refs, or `--cached` against `HEAD` when `from` is
/// `None` (the staged review). The auto-download scan reads
/// extensions off these names.
pub fn diff_file_names(
    repo: &std::path::Path,
    from: Option<&str>,
    to: &str,
) -> Result<Vec<String>, GitError> {
    let mut args = vec!["diff", "--name-only"];
    match from {
        Some(from) => {
            args.push(from);
            args.push(to);
        }
        None => {
            args.push("--cached");
            args.push(to);
        }
    }
    let stdout = git(repo, &args)?;
    Ok(stdout
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// A reference must not open with `-`: git would read it as one of its own
/// options instead of the argument it is. The names reach here from the
/// repository itself — branch listings, a user's `init.defaultBranch` —
/// so the guard is cheap hardening, not a formality; rediff-core applies
/// the same one.
fn ensure_ref(reference: &str) -> Result<(), GitError> {
    if reference.starts_with('-') {
        return Err(GitError::new(format!(
            "the git reference `{reference}` must not start with `-`"
        )));
    }
    Ok(())
}

/// The `for-each-ref` format every branch listing shares: short name,
/// symbolic-ref target (empty for real branches), committer date.
const REF_FORMAT: &str = "%(refname:short)%09%(symref)%09%(committerdate:raw)";

/// Local branches only: most recent commit first — the branch
/// the reviewer works on usually carries the newest commit.
pub fn list_branches(repo: &std::path::Path) -> Result<Vec<String>, GitError> {
    list_refs(repo, "refs/heads")
}

/// The remote-tracking branches a local branch does **not** mirror:
/// `origin/feature-x` hides while local `feature-x` exists, so the
/// picker never shows the same branch twice — what's left are the refs
/// without a local twin (pushed from another machine, say). They
/// reflect the last fetch — the app never fetches on the user's behalf.
pub fn list_remote_branches(repo: &std::path::Path) -> Result<Vec<String>, GitError> {
    let mirrored = list_branches(repo)?;
    Ok(list_refs(repo, "refs/remotes")?
        .into_iter()
        .filter(|name| !has_local_twin(name, &mirrored))
        .collect())
}

/// Whether `origin/feature-x` has a local twin: a remote name is
/// `<remote>/<branch>`, so everything past the first slash is the
/// branch name — `feature/x` included.
fn has_local_twin(remote_name: &str, local: &[String]) -> bool {
    remote_name
        .split_once('/')
        .is_some_and(|(_, branch)| local.iter().any(|name| name == branch))
}

/// List the refs under `namespace` as short names, most recent commit
/// first — one `for-each-ref` call carrying each ref's committer date.
/// Equal dates fall back to the name, ascending. Symbolic refs are
/// skipped: they name pointers, not branches — `<remote>/HEAD` and the
/// like among them.
fn list_refs(repo: &std::path::Path, namespace: &str) -> Result<Vec<String>, GitError> {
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
            if name.is_empty() || !symref.trim().is_empty() {
                return None;
            }
            // `committerdate:raw` is the timestamp plus its zone offset;
            // the leading token is the timestamp. An unparseable date
            // sorts as "oldest" rather than dropping the ref — every
            // branch is reviewable.
            let timestamp = date.split_whitespace().next().unwrap_or("0");
            Some((name.to_owned(), timestamp.parse().unwrap_or(0)))
        })
        .collect();
    refs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(refs.into_iter().map(|(name, _)| name).collect())
}

/// The checked-out branch (`symbolic-ref --short HEAD`). A detached HEAD
/// or an unreadable ref is simply `None` — no marker.
pub fn current_branch(repo: &std::path::Path) -> Option<String> {
    git_quiet(repo, &["symbolic-ref", "--short", "HEAD"]).filter(|name| !name.is_empty())
}

/// A ref as a display name: `refs/heads/main` and
/// `refs/remotes/origin/main` both read as `main` — whatever remote holds
/// it, the display names the branch.
pub fn short_ref(reference: &str) -> &str {
    if let Some(name) = reference.strip_prefix("refs/heads/") {
        return name;
    }
    // `refs/remotes/<remote>/<branch>`: the remote's own name goes with
    // the prefix; a bare `refs/remotes/<remote>` keeps what there is.
    if let Some(rest) = reference.strip_prefix("refs/remotes/") {
        return rest.split_once('/').map_or(rest, |(_, branch)| branch);
    }
    reference
}

/// The staged state: how many files are in the index but not yet in
/// `HEAD`, and by how many lines. This is what the "staged changes"
/// review shows — unstaged edits and untracked files do not count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkingTreeStats {
    pub files: usize,
    pub added: usize,
    pub deleted: usize,
}

/// The staged state, `None` when the index matches `HEAD`. One read:
/// `diff --cached --numstat HEAD` — the file count and the line sums
/// come from the same listing. Binary files report `-` instead of
/// counts and contribute nothing to the sums.
pub fn working_tree_stats(repo: &std::path::Path) -> Result<Option<WorkingTreeStats>, GitError> {
    let numstat = git(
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
    )?;
    if numstat.is_empty() {
        return Ok(None);
    }
    let mut added = 0;
    let mut deleted = 0;
    for line in numstat.lines() {
        // A numstat line is `added \t deleted \t path`; the two leading
        // cells are what matter.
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

// ----------------------------------------------------------------------
// The repo watcher: fingerprints of the git state a review was fetched
// from, so the app can tell "the repository moved" from "the repository
// stands as it was".
// ----------------------------------------------------------------------

/// The commit SHA a ref names: `git rev-parse --verify --quiet <ref>`.
///
/// `None` when the ref does not exist — `--quiet` turns the missing-ref
/// exit into a silent one — and an error when git itself failed (a
/// broken repository, say): the two must never be confused. The watcher
/// reads a vanished ref as the change it is; a failed command is no
/// signal at all.
pub fn rev_parse_commit(
    repo: &std::path::Path,
    reference: &str,
) -> Result<Option<String>, GitError> {
    ensure_ref(reference)?;
    let output = git_output(repo, &["rev-parse", "--verify", "--quiet", reference])?;
    match output.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        )),
        // `--quiet`: a ref that does not exist exits 1 without a word.
        Some(1) => Ok(None),
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            Err(GitError::new(if stderr.is_empty() {
                format!("git rev-parse {reference} failed")
            } else {
                stderr
            }))
        }
    }
}

/// The staged state's fingerprint: a digest over HEAD and the staged
/// numstat. A commit, a checkout, staging or unstaging a file, or a
/// staged line-count change all move it. An edit that keeps the staged
/// shape *and* its line counts does not — the watcher trades that
/// blind spot for a check that stays cheap on big repositories (no
/// patch bytes are read).
pub fn working_tree_fingerprint(repo: &std::path::Path) -> Result<String, GitError> {
    let head = git(repo, &["rev-parse", "HEAD"])?;
    let numstat = git(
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
    )?;
    Ok(digest(&[head.as_str(), numstat.as_str()]))
}

/// A hex SHA-256 over length-prefixed parts: no two part tuples hash
/// alike, whatever the parts contain — a fingerprint is only ever
/// compared for equality, never read.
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
            // Writing to a String fails only on bad formatting; the
            // two-digit hex never fails.
            let _ = write!(hex, "{byte:02x}");
            hex
        })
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
    ensure_ref(branch)?;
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
///
/// The assumption is one rediff process at a time: a second running
/// instance's live review worktrees carry the same prefix and would be
/// pruned under its feet.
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

/// The default branch `D`: the repository's own answer first — a clone
/// sets `origin/HEAD` to the remote's default, and it outranks any guess
/// — then the first existing of `main, master, dev, develop, trunk,
/// default`: local branch first, then `origin/<name>`. Nothing of the six
/// resolves: fall back to `git var GIT_DEFAULT_BRANCH`, whose answer must
/// itself resolve to an existing local or `origin/` ref. Nothing at all:
/// an error.
pub fn default_branch_ref(repo: &std::path::Path) -> Result<String, GitError> {
    const CANDIDATES: [&str; 6] = ["main", "master", "dev", "develop", "trunk", "default"];
    // `origin/HEAD`'s target is a real ref — `refs/remotes/origin/main`,
    // the shape the callers need — and `--verify` answers `None` for a
    // missing or dangling symbolic ref, so a repository without one
    // simply falls through to the heuristic below.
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

/// The closest branching point: `git merge-base <X> <D-ref>` → SHA. Two
/// failures to guard: unrelated histories (git exits 1) and X == D — git
/// does *not* fail there (a commit is its own merge-base), so the two
/// sides are normalized to full ref names and compared first. (Name
/// comparison, not SHA: two branches sitting on one commit still have a
/// legitimate — if empty — diff.)
pub fn merge_base(
    repo: &std::path::Path,
    branch: &str,
    default_ref: &str,
) -> Result<String, GitError> {
    ensure_ref(branch)?;
    ensure_ref(default_ref)?;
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
    use crate::testutil::{raw_checkout, repo_with_branches, run_git};

    /// An empty commit at a fixed committer date — the date-sorted
    /// listing needs control over the clock. Isolated from the machine's
    /// gitconfig like [`run_git`](crate::testutil::run_git).
    fn commit_at(repo: &std::path::Path, date: &str, message: &str) {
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
    fn branches_sort_by_commit_date_with_name_as_tie_break() {
        let dir = repo_with_branches();
        let repo = dir.path();
        // Both branches sit on the initial commit — equal dates — so the
        // name tie-break decides: `feature` before `main`.
        assert_eq!(
            list_branches(repo).expect("list"),
            vec!["feature".to_owned(), "main".to_owned()]
        );

        // A far-future commit on `main` lifts it above `feature` —
        // against the alphabetical order.
        raw_checkout(repo, "main");
        commit_at(repo, "2099-01-01T00:00:00", "main moves");
        assert_eq!(
            list_branches(repo).expect("list"),
            vec!["main".to_owned(), "feature".to_owned()]
        );
    }

    #[test]
    fn remote_branches_hide_local_twins_and_skip_symbolic_refs() {
        // An origin repository: `main` from January, `hotfix` from
        // March, `topic` from June.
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

        // A fresh clone checks out the origin's HEAD (`topic`) — the
        // only local branch — and carries the remote refs, including
        // the `origin/HEAD` symbolic ref.
        let work = tempfile::tempdir().expect("tempdir");
        run_git(
            work.path(),
            &["clone", "-q", origin_repo.to_str().expect("utf8 path"), "."],
        );

        // `origin/topic` hides behind the local `topic`; `origin/HEAD`
        // is a pointer, not a branch. What remains is date-sorted:
        // March before January.
        assert_eq!(
            list_remote_branches(work.path()).expect("list"),
            vec!["origin/hotfix".to_owned(), "origin/main".to_owned()]
        );
        // The local listing is unaffected: the clone's own branch only.
        assert_eq!(
            list_branches(work.path()).expect("list"),
            vec!["topic".to_owned()]
        );
    }

    #[test]
    fn remote_branches_are_empty_without_remotes() {
        let dir = repo_with_branches();
        assert_eq!(
            list_remote_branches(dir.path()).expect("list"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn working_tree_stats_is_none_when_clean_and_counts_staged_only() {
        let dir = repo_with_branches();
        let repo = dir.path();
        assert_eq!(working_tree_stats(repo).expect("stats"), None);

        // A tracked baseline, then an unstaged edit plus an untracked
        // file: neither is in the index, so the staged state is clean.
        std::fs::write(repo.join("tracked.txt"), "x\n").expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "tracked baseline"]);
        std::fs::write(repo.join("tracked.txt"), "y\nz\nw\n").expect("write");
        std::fs::write(repo.join("untracked.txt"), "loose\n").expect("write");
        assert_eq!(working_tree_stats(repo).expect("stats"), None);

        // Stage only the edit (`x` out; `y`, `z`, `w` in): the badge
        // counts the staged change, not the untracked file.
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
        // Grow the binary past git's first-bytes heuristic and stage
        // it: still binary.
        std::fs::write(repo.join("bin.dat"), [0u8, 1, 2, 0, 3]).expect("write");
        run_git(repo, &["add", "bin.dat"]);

        // The file counts; numstat reports `-` for binary rows, so the
        // line sums stay at zero.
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
    fn short_ref_strips_its_prefixes() {
        assert_eq!(short_ref("refs/heads/main"), "main");
        assert_eq!(short_ref("refs/remotes/origin/main"), "main");
        // Any remote, not just origin — and a nested branch name keeps
        // its shape past the remote.
        assert_eq!(short_ref("refs/remotes/upstream/main"), "main");
        assert_eq!(short_ref("refs/remotes/origin/feature/x"), "feature/x");
        assert_eq!(short_ref("HEAD"), "HEAD");
    }

    #[test]
    fn rev_parse_commit_resolves_refs_and_reports_missing_ones() {
        let dir = repo_with_branches();
        let repo = dir.path();
        // An existing branch: its tip SHA, the same one plain git reads.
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
        // A branch deleted under the watcher's feet vanishes the same way.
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
        // An unstaged untracked file does not move it — the index is
        // what counts.
        std::fs::write(repo.join("loose.txt"), "wip\n").expect("write");
        assert_eq!(
            working_tree_fingerprint(repo).expect("fingerprint"),
            stable
        );
        // Staging it does…
        run_git(repo, &["add", "loose.txt"]);
        let dirty = working_tree_fingerprint(repo).expect("fingerprint");
        assert_ne!(dirty, stable);
        // …and so does committing it on top (HEAD moves, the index
        // empties with it).
        run_git(repo, &["commit", "-qm", "loose work"]);
        let committed = working_tree_fingerprint(repo).expect("fingerprint");
        assert_ne!(committed, dirty);
        // A further staged edit that changes the line counts moves
        // it too.
        std::fs::write(repo.join("loose.txt"), "wip\nmore\n").expect("write");
        run_git(repo, &["add", "loose.txt"]);
        assert_ne!(
            working_tree_fingerprint(repo).expect("fingerprint"),
            committed
        );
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
        // An origin whose default branch is not one of the six the
        // heuristic knows: `release`.
        let origin = tempfile::tempdir().expect("tempdir");
        run_git(
            origin.path(),
            &["init", "-q", "--initial-branch=release", "."],
        );
        std::fs::write(origin.path().join("base.txt"), "b\n").expect("write");
        run_git(origin.path(), &["add", "-A"]);
        run_git(origin.path(), &["commit", "-qm", "origin base"]);

        // The clone carries `origin/HEAD` pointing at the remote's
        // default — the repository's own answer, which outranks the
        // heuristic (the six names find nothing here) and `git var`.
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
        // A `-`-opening name would be read as one of git's options
        // instead of the argument: the guard refuses it before the run.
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
