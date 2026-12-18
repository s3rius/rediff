//! The review worker (§5.4): one dedicated OS thread owning the git +
//! split pipeline, with its own tokio runtime.
//!
//! The [`Splitter`](rediff_core::Splitter) futures are deliberately `!Send`,
//! so the session can never live on the GPUI executor's move-across-threads
//! path — it lives here, on one thread, sequentially. The UI sends jobs
//! over a channel; a new job supersedes queued ones (latest wins), and the
//! UI stamps every result with a generation counter, so a slow result for
//! an abandoned branch is simply ignored.
//!
//! The worker also owns the temporary review worktrees: a branch review
//! materializes its branch, detached, under the temp directory, and the
//! worker removes it when the session ends — the screen popping, a
//! superseding review, or the shutdown. A session that ends badly leaves
//! its worktree to the prune at the next project open.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};

use futures::channel::oneshot;
use gpui_kit::component::diff::DiffFile;
use rediff_core::{DiskCache, Iteration, RigClient, Splitter, fetch_branch_diff, repo_root};

use crate::git;

/// Unchanged lines every review-diff hunk carries (§5.3): git's default
/// three leave the diff viewer nothing to fold — its disclosure buttons,
/// which reveal the hidden unchanged lines, only exist when the patch
/// carries more than the viewer shows (three by default) — so the review
/// fetch widens every hunk. The split pipeline reads this diff; its
/// context stops here so the LLM sees hunks, not whole files.
const REVIEW_DIFF_CONTEXT: usize = 20;

/// The display diff's context (§6.4): far beyond any file's length — git
/// clamps it to the file, so every hunk carries the whole of its file.
/// The viewer's fold disclosures can only reveal lines the patch carries,
/// and they step twenty at a time; this is what lets them reveal an
/// entire file. Fetched once per review, off the UI thread.
const REVIEW_DISPLAY_CONTEXT: usize = 1_000_000;

/// What the UI learns about a project once its git state is known.
pub struct ProjectInfo {
    pub repo_root: PathBuf,
    /// Local branches, sorted alphabetically.
    pub branches: Vec<String>,
    /// The checked-out branch, `None` on a detached HEAD.
    pub current: Option<String>,
}

/// A unit of work for the worker thread. Every job carries the UI's
/// generation counter — results for superseded generations are ignored.
pub enum Job {
    /// Resolve `folder` to its repository root and list its branches.
    OpenProject {
        folder: PathBuf,
        generation: u64,
        reply: oneshot::Sender<Outcome>,
    },
    /// Re-read the branch list and the current marker (the tree may have
    /// moved outside the app since the last read).
    RefreshBranches {
        repo: PathBuf,
        generation: u64,
        reply: oneshot::Sender<Outcome>,
    },
    /// The full review flow (§5.3): default branch → merge-base guard →
    /// committed diff (ref-vs-ref) → display diff → temp worktree → split.
    Review {
        repo: PathBuf,
        branch: String,
        config: rediff_core::RediffConfig,
        generation: u64,
        reply: oneshot::Sender<Outcome>,
    },
    /// Re-run the review flow for `branch` and re-group the hunks, steered
    /// by an optional reviewer comment (§6.4): the comment bases on the
    /// newest iteration and joins the conversation the model corrects
    /// itself with. Replies exactly like a Review.
    Regenerate {
        repo: PathBuf,
        branch: String,
        config: rediff_core::RediffConfig,
        /// The reviewer's comment; `None` re-runs the split as-is.
        comment: Option<String>,
        generation: u64,
        reply: oneshot::Sender<Outcome>,
    },
    /// The review screen went away: drop the worktree its session
    /// created. Fire-and-forget — cleanup is best-effort, and anything
    /// missed prunes at the next project open.
    CleanupWorktree,
}

impl Job {
    const fn generation(&self) -> u64 {
        match self {
            Self::OpenProject { generation, .. }
            | Self::RefreshBranches { generation, .. }
            | Self::Review { generation, .. }
            | Self::Regenerate { generation, .. } => *generation,
            // Cleanup carries no generation — there is no result to
            // supersede.
            Self::CleanupWorktree => 0,
        }
    }
}

/// The worktrees live review sessions hold: pairs of (main repo, the
/// worktree created for it). The worker owns their lifecycle — screen
/// pop, superseding review, and shutdown each drain the list.
type LiveWorktrees = Vec<(PathBuf, PathBuf)>;

/// A finished review (§5.3): the split iteration plus each chunk's
/// display files (§6.4), synthesized on the worker thread. A chunk's
/// display files are its files carrying their whole file — with only
/// the marked hunks — so the viewer's fold disclosures reveal the
/// entire file without two chunks of one file rendering alike.
pub struct ReviewResult {
    pub iteration: Iteration,
    /// Parallel to `iteration.stack`: the display files per chunk, one
    /// set per Tests filter state. An empty set (a failed synthesis)
    /// falls back to the chunk's own parsed diff in the UI.
    pub chunk_display: Vec<ChunkDisplay>,
}

/// A chunk's display files (§6.4), one set per Tests filter state: its
/// files carrying their whole file, with only the hunks that state
/// keeps marked — production hunks for `Without`, test hunks for
/// `Only`, every hunk for `With`. The fold disclosures step through
/// the file whatever the filter shows.
pub struct ChunkDisplay {
    /// The unfiltered set: every hunk of the chunk marked.
    pub with: Vec<DiffFile>,
    /// The production-only set: test hunks fallen back to base content.
    pub without: Vec<DiffFile>,
    /// The test-only set: production hunks fallen back to base content.
    pub only: Vec<DiffFile>,
}

/// What comes back. Every failure path is a string — the UI surfaces it
/// verbatim as a copyable notification (§3 #6).
pub enum Outcome {
    Project(Result<ProjectInfo, String>),
    Review(Result<ReviewResult, String>),
}

/// The UI-side handle: clone-free sends into the worker's inbox. Every
/// screen that dispatches jobs holds a clone — one inbox, one thread.
#[derive(Clone)]
pub struct WorkerHandle {
    tx: Sender<Job>,
}

impl WorkerHandle {
    /// Queue `job`. Returns false when the worker is gone — the app should
    /// treat that as fatal-ish and notify, though in practice it never is.
    pub fn send(&self, job: Job) -> bool {
        self.tx.send(job).is_ok()
    }
}

/// Start the worker thread. The thread outlives every view: it exits when
/// its inbox sender is dropped (app shutdown).
pub fn spawn() -> WorkerHandle {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("rediff-review".to_owned())
        .spawn(move || run(&rx))
        .expect("the review worker thread spawns");
    WorkerHandle { tx }
}

/// The worker loop: receive a job, drain the inbox down to the latest one
/// (latest wins), run it, reply. A single sequential thread means two
/// rapid branch clicks can never interleave their review flows — and the
/// worktree cleanup rides the same serialization.
fn run(rx: &Receiver<Job>) {
    // A current-thread runtime with every driver: the core's pipeline uses
    // tokio::process and tasks, all of which run fine on one thread — and
    // the `!Send` split futures never leave it.
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!("the review worker cannot start its runtime: {err}");
            return;
        }
    };

    // The worktrees live sessions hold: the worker owns them — screen
    // pop, a superseding review, and the shutdown each drain the list.
    let mut live_worktrees: LiveWorktrees = Vec::new();

    while let Ok(job) = rx.recv() {
        // Latest-job-wins: anything queued behind the received job
        // supersedes it. Their oneshot replies drop with the jobs, and the
        // awaiting UI tasks resolve to "no outcome" — ignored by the
        // generation guard. A dropped `CleanupWorktree` leaks nothing: a
        // superseding review clears the list before creating its own
        // worktree, and the shutdown drains whatever is left.
        let mut job = job;
        while let Ok(next) = rx.try_recv() {
            job = next;
        }
        tracing::debug!("running job generation {}", job.generation());
        // The job is consumed: every branch takes its reply sender out and
        // answers it. A dropped sender resolves the UI side to "no
        // outcome", which the generation guard ignores.
        match job {
            Job::OpenProject { folder, reply, .. } => {
                let _ = reply.send(execute_open(&runtime, &folder));
            }
            Job::RefreshBranches { repo, reply, .. } => {
                let _ = reply.send(Outcome::Project(project_info(&repo)));
            }
            Job::Review {
                repo,
                branch,
                config,
                reply,
                ..
            } => {
                // A fresh session: a worktree a previous one left behind
                // is abandoned — remove it before this review creates
                // its own.
                clear_worktrees(&mut live_worktrees);
                let _ = reply.send(Outcome::Review(review(
                    &runtime,
                    &repo,
                    &branch,
                    &config,
                    &mut live_worktrees,
                )));
            }
            Job::Regenerate {
                repo,
                branch,
                config,
                comment,
                reply,
                ..
            } => {
                let _ = reply.send(Outcome::Review(regenerate(
                    &runtime,
                    &repo,
                    &branch,
                    &config,
                    comment,
                    &mut live_worktrees,
                )));
            }
            Job::CleanupWorktree => clear_worktrees(&mut live_worktrees),
        }
    }
    // Shutdown: the channel closed — drop whatever the last session still
    // held. Best-effort like all cleanup.
    clear_worktrees(&mut live_worktrees);
}

/// Remove every tracked worktree. Best-effort by contract: a failure is
/// logged, never propagated — the prune at the next project open is the
/// safety net.
fn clear_worktrees(live: &mut LiveWorktrees) {
    for (repo, path) in live.drain(..) {
        match git::worktree_remove(&repo, &path) {
            Ok(()) => tracing::debug!("removed worktree `{}`", path.display()),
            Err(err) => tracing::warn!("could not remove worktree `{}`: {err}", path.display()),
        }
    }
}

/// The worktree this session reviews `branch` in: the live one when it is
/// still on disk — a re-generate reuses it, a fresh checkout per comment
/// round-trip would be wasteful — and a new one otherwise. A fresh review
/// arrives after its caller cleared the list, so it always creates.
fn ensure_worktree(
    repo: &std::path::Path,
    branch: &str,
    live: &mut LiveWorktrees,
) -> Result<PathBuf, String> {
    if let Some(pos) = live
        .iter()
        .position(|(tracked, _)| tracked.as_path() == repo)
    {
        let path = live[pos].1.clone();
        if path.is_dir() {
            return Ok(path);
        }
        // The directory is gone from under us: drop the stale entry —
        // the fresh checkout below replaces it. Its administrative entry
        // prunes at the next project open.
        live.remove(pos);
    }
    let path = git::worktree_add_detached(repo, branch).map_err(|err| err.to_string())?;
    live.push((repo.to_path_buf(), path.clone()));
    Ok(path)
}

/// Resolve `folder` to its repository root and list its branches.
fn execute_open(runtime: &tokio::runtime::Runtime, folder: &std::path::Path) -> Outcome {
    // repo_root doubles as the "is this a git repository?" check: its
    // failure is exactly the not-a-repo notification (§6.2).
    let repo = runtime
        .block_on(repo_root(folder))
        .map_err(|err| format!("`{}` is not a git repository ({err})", folder.display()));
    match repo {
        Ok(repo) => {
            // Stale worktrees of sessions that ended badly go first.
            // Best-effort: a prune failure must not block opening.
            if let Err(err) = git::prune_temp_worktrees(&repo) {
                tracing::warn!(
                    "could not prune stale rediff worktrees of `{}`: {err}",
                    repo.display()
                );
            }
            match project_info(&repo) {
                Ok(info) => Outcome::Project(Ok(info)),
                Err(err) => Outcome::Project(Err(err)),
            }
        }
        Err(err) => Outcome::Project(Err(err)),
    }
}

/// Branch list + current marker for an already-resolved repo root. An
/// empty list is a failure (§6.7 "no branches"): the app stays put and
/// notifies rather than rendering an empty Project view.
fn project_info(repo: &std::path::Path) -> Result<ProjectInfo, String> {
    let branches = git::list_branches(repo).map_err(|err| err.to_string())?;
    if branches.is_empty() {
        return Err(format!(
            "`{}` has no local branches — commit something first",
            repo.display()
        ));
    }
    Ok(ProjectInfo {
        repo_root: repo.to_path_buf(),
        current: git::current_branch(repo),
        branches,
    })
}

/// The review flow (§5.3), sequentially: resolve the default branch `D`,
/// guard the comparison against the branch sitting on `D` itself, fetch
/// the committed diff (ref-vs-ref) and the display diff (the same range
/// with whole-file context, §6.4), materialize the branch in a temporary
/// detached worktree, and split against it. Any failure comes back as a
/// message; the user's workspace is never touched — the review writes
/// nothing outside the temp directory, and the worktree goes with the
/// session.
fn review(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    branch: &str,
    config: &rediff_core::RediffConfig,
    live: &mut LiveWorktrees,
) -> Result<ReviewResult, String> {
    let (result, _session) = review_with_session(runtime, repo, branch, config, live)?;
    Ok(result)
}

/// Re-run the review flow and re-group the hunks (§6.4): with a comment,
/// the comment bases on the newest iteration — the one the screen shows
/// — joins the conversation, and the LLM corrects its own grouping; the
/// fresh iteration replaces the one on screen. Without a comment the
/// split re-runs as-is; the store makes an unchanged diff cheap and
/// stable. The re-run is the full flow: commits the branch gained since
/// the last review split fresh, and the session's worktree is reused.
fn regenerate(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    branch: &str,
    config: &rediff_core::RediffConfig,
    comment: Option<String>,
    live: &mut LiveWorktrees,
) -> Result<ReviewResult, String> {
    let (mut result, mut session) = review_with_session(runtime, repo, branch, config, live)?;
    if let Some(comment) = comment {
        // The comment bases on the iteration on screen — the newest one
        // the session holds.
        let base = session.iterations().len().saturating_sub(1);
        result.iteration = runtime
            .block_on(session.comment(&comment, base))
            .map_err(|err| err.to_string())?;
    }
    Ok(result)
}

/// The split session the review flow runs: the config, the repo, the LLM
/// client, the results store, and the iteration history it accumulates.
type SplitSession = Splitter<RigClient, DiskCache>;

/// The review flow itself, keeping the split session alive: [`review`]
/// drops it; [`regenerate`] comments on it.
fn review_with_session(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    branch: &str,
    config: &rediff_core::RediffConfig,
    live: &mut LiveWorktrees,
) -> Result<(ReviewResult, SplitSession), String> {
    let default_ref = git::default_branch_ref(repo)
        .map_err(|err| format!("cannot resolve the default branch: {err}"))?;
    // The branching point guards the self-comparison — a branch sitting
    // on the default branch has no committed diff against itself — and
    // names the comparison in the error. The diff itself is the
    // three-dot range; git resolves the merge-base on its own.
    git::merge_base(repo, branch, &default_ref).map_err(|err| {
        format!("cannot find the branching point between `{branch}` and `{default_ref}`: {err}")
    })?;

    // The key is computed from the raw diff inside the splitter, so the
    // fetch runs even on a cache hit — the same trade the CLI makes. The
    // context is widened (REVIEW_DIFF_CONTEXT): the viewer folds unchanged
    // lines behind its disclosure buttons, and they need lines to fold.
    let raw = runtime
        .block_on(fetch_branch_diff(
            repo,
            &default_ref,
            branch,
            REVIEW_DIFF_CONTEXT,
        ))
        .map_err(|err| err.to_string())?;

    // The display patch (§6.4): the same committed diff — same range,
    // same hardened fetch — with whole-file context. It stays raw text
    // until the split: each chunk's view of it is synthesized per file
    // afterwards. A failure here is not fatal: the chunks' own diffs
    // stand in, with the narrower context they carry.
    let display_patch = match runtime.block_on(fetch_branch_diff(
        repo,
        &default_ref,
        branch,
        REVIEW_DISPLAY_CONTEXT,
    )) {
        Ok(patch) => patch,
        Err(err) => {
            tracing::warn!("the display diff could not be fetched: {err}");
            String::new()
        }
    };

    // The worktree (§5.3): the branch's tip materialized under the temp
    // directory, so routing and the LSP servers resolve symbols against
    // exactly the content the diff describes — without checking the
    // branch out over the user's workspace. Created only once the diff
    // is in hand: a review that fails before this point leaves nothing
    // behind.
    let worktree = ensure_worktree(repo, branch, live)?;

    let client = RigClient::new(&config.llm);
    let mut splitter = Splitter::new(config.clone(), worktree, client, DiskCache);
    let iteration = runtime
        .block_on(splitter.split(&raw))
        .map_err(|err| err.to_string())?;

    // Each chunk's display files (§6.4): its files carrying their whole
    // file with only the marked hunks — one set per Tests filter state,
    // so the fold disclosures step through the entire file whatever the
    // filter shows, and two chunks of one file still render their own
    // hunks. A set whose synthesis fails to parse falls back to the
    // chunk's own diff in the UI.
    let chunk_display: Vec<ChunkDisplay> = iteration
        .stack
        .iter()
        .map(|chunk| {
            let is_test = |id: usize| chunk.test_hunks.contains(&id);
            ChunkDisplay {
                with: display_files(&display_patch, &chunk.diff),
                without: display_files(
                    &display_patch,
                    &crate::chunk_display::filter_hunks(&chunk.diff, &chunk.hunk_ids, |id| {
                        !is_test(id)
                    }),
                ),
                only: display_files(
                    &display_patch,
                    &crate::chunk_display::filter_hunks(&chunk.diff, &chunk.hunk_ids, is_test),
                ),
            }
        })
        .collect();
    Ok((
        ReviewResult {
            iteration,
            chunk_display,
        },
        splitter,
    ))
}

/// One chunk's display files for `chunk_text` (§6.4): the display patch
/// rewritten to that text's hunks and parsed. An empty text yields an
/// empty set — nothing to mark; a patch that does not parse warns and
/// yields an empty set, the UI falling back to the chunk's own diff.
fn display_files(display_patch: &str, chunk_text: &str) -> Vec<DiffFile> {
    if chunk_text.is_empty() {
        return Vec::new();
    }
    let patch = crate::chunk_display::synthesize(display_patch, chunk_text);
    match DiffFile::parse(&patch) {
        Ok(files) => files,
        Err(err) => {
            tracing::warn!("the display patch does not parse: {err}");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway repository with a `feature` branch off `main`.
    fn repo_with_branches() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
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
    fn ensure_worktree_creates_once_and_reuses_while_the_directory_lives() {
        let dir = repo_with_branches();
        let repo = dir.path();
        let mut live: LiveWorktrees = Vec::new();

        let first = ensure_worktree(repo, "feature", &mut live).expect("create");
        assert!(first.is_dir());
        // A re-generate reuses the live worktree — no second checkout.
        let second = ensure_worktree(repo, "feature", &mut live).expect("reuse");
        assert_eq!(first, second);
        assert_eq!(live.len(), 1);

        // The directory gone from under us (a tmp cleaner, a reboot):
        // the next round creates a fresh one.
        std::fs::remove_dir_all(&first).expect("remove");
        let third = ensure_worktree(repo, "feature", &mut live).expect("recreate");
        assert_ne!(first, third);
        assert!(third.is_dir());
        assert_eq!(live.len(), 1);

        clear_worktrees(&mut live);
        assert!(!third.exists());
    }

    #[test]
    fn clear_worktrees_removes_everything_it_tracks() {
        let dir = repo_with_branches();
        let repo = dir.path();
        let mut live: LiveWorktrees = Vec::new();
        let path = ensure_worktree(repo, "feature", &mut live).expect("create");
        assert!(path.is_dir());

        clear_worktrees(&mut live);
        assert_eq!(live, LiveWorktrees::new());
        assert!(!path.exists());
    }
}
