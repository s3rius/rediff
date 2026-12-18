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
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use futures::channel::mpsc as fmpsc;
use futures::channel::oneshot;
use gpui_kit::component::diff::DiffFile;
use rediff_core::{
    DiskCache, Iteration, RigClient, SplitEvent, SplitObserver, Splitter, fetch_branch_diff,
    fetch_diff_with_context, repo_root,
};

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

/// The repo watcher's polling period (§ watcher): how often each visible
/// page re-reads the git state behind it — the branch list on the project
/// page, the reviewed target's fingerprint on the review page. Five
/// seconds is fast enough to feel live, slow enough to stay out of the
/// way of real work: every poll is a handful of git reads on the worker
/// thread.
pub const REPO_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// What the UI learns about a project once its git state is known.
/// The watcher compares fresh reads against the state the picker was
/// built from (§ watcher), so every field takes part in the equality.
#[derive(Clone, PartialEq, Eq)]
pub struct ProjectInfo {
    pub repo_root: PathBuf,
    /// Local branches, most recent commit first (§6.3).
    pub branches: Vec<String>,
    /// The remote-tracking branches (`origin/feature-x`), most recent
    /// commit first — they reflect the last fetch, the app never
    /// fetches on the user's behalf. Empty without remotes (§6.3).
    pub remote_branches: Vec<String>,
    /// The checked-out branch, `None` on a detached HEAD.
    pub current: Option<String>,
    /// The resolved default branch as a display name (`main`) — what
    /// every branch review compares against. `None` when the heuristic
    /// finds nothing: branch rows then carry no `→ base` label.
    pub default_branch: Option<String>,
    /// The working tree's uncommitted state, `None` when it is clean —
    /// the picker hides the uncommitted row then.
    pub working_tree: Option<git::WorkingTreeStats>,
}

/// What a review session reviews (§5.3). A `PullRequest` variant slots
/// in when the GitHub integration lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewTarget {
    /// The main workspace's uncommitted changes — staged + unstaged vs
    /// HEAD plus untracked synthesis. No worktree: the tree itself is
    /// what gets reviewed.
    WorkingTree,
    /// A branch's committed diff against the default branch, materialized
    /// in a temporary detached worktree.
    Branch { branch: String },
}

/// What the review header names (§6.4): `source` is what is reviewed —
/// a branch, or the working tree — and `comparison` what it is weighed
/// against when there is one: `main @ 4a2f1c9` for a branch review, the
/// branch the tree sits on for a working-tree review.
#[derive(Debug, Clone)]
pub struct ReviewDescription {
    pub source: String,
    pub comparison: Option<String>,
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
    /// The repo watcher's fingerprint query (§ watcher): the target's
    /// current git state — the branch's tip SHA or the working tree's
    /// shape digest — which the review page compares against the
    /// fingerprint its split ran on. `Ok(None)` means the branch is
    /// gone; an `Err` means git itself failed and the watcher stays
    /// quiet this tick rather than cry wolf.
    RepoFingerprint {
        repo: PathBuf,
        target: ReviewTarget,
        generation: u64,
        reply: oneshot::Sender<Outcome>,
    },
    /// The full review flow (§5.3) for a target: a branch resolves the
    /// default branch, guards the merge-base, fetches the committed diff
    /// (ref-vs-ref), materializes the worktree, and splits; the working
    /// tree diffs against HEAD with synthesis and splits in place.
    /// `progress` carries the split's progress events out to the UI.
    Review {
        repo: PathBuf,
        target: ReviewTarget,
        config: rediff_core::RediffConfig,
        generation: u64,
        reply: oneshot::Sender<Outcome>,
        progress: fmpsc::UnboundedSender<SplitEvent>,
    },
    /// Re-run the review flow for `target` and re-group the hunks,
    /// steered by an optional reviewer comment (§6.4): the comment bases
    /// on the newest iteration and joins the conversation the model
    /// corrects itself with. Replies exactly like a Review; `progress`
    /// carries the re-grouping's events out to the UI.
    Regenerate {
        repo: PathBuf,
        target: ReviewTarget,
        config: rediff_core::RediffConfig,
        /// The reviewer's comment; `None` re-runs the split as-is.
        comment: Option<String>,
        generation: u64,
        reply: oneshot::Sender<Outcome>,
        progress: fmpsc::UnboundedSender<SplitEvent>,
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
            | Self::RepoFingerprint { generation, .. }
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
    /// The header breadcrumb for this review (§6.4).
    pub description: ReviewDescription,
    /// The repo-state fingerprint the reviewed diff was fetched from
    /// (§ watcher): the branch's tip SHA or the working tree's shape
    /// digest. The review page watches for it moving and tells the
    /// reviewer the split is outdated when it does. `None` when the
    /// fingerprint could not be determined — the watcher stays quiet
    /// for such reviews.
    pub fingerprint: Option<String>,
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
    /// The watcher's fingerprint answer (§ watcher): `Ok(None)` is a
    /// branch that no longer exists — a change like any other; `Err` a
    /// git failure the watcher ignores rather than surfaces.
    Fingerprint(Result<Option<String>, String>),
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
            Job::RepoFingerprint {
                repo,
                target,
                reply,
                ..
            } => {
                let _ = reply.send(Outcome::Fingerprint(repo_fingerprint(&repo, &target)));
            }
            Job::Review {
                repo,
                target,
                config,
                reply,
                progress,
                ..
            } => {
                // A fresh session: a worktree a previous one left behind
                // is abandoned — remove it before this review creates
                // its own.
                clear_worktrees(&mut live_worktrees);
                let _ = reply.send(Outcome::Review(review(
                    &runtime,
                    &repo,
                    &target,
                    &config,
                    &mut live_worktrees,
                    progress,
                )));
            }
            Job::Regenerate {
                repo,
                target,
                config,
                comment,
                reply,
                progress,
                ..
            } => {
                let _ = reply.send(Outcome::Review(regenerate(
                    &runtime,
                    &repo,
                    &target,
                    &config,
                    comment,
                    &mut live_worktrees,
                    progress,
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

/// Branch list + current marker + working-tree state for an
/// already-resolved repo root. An empty branch list is a failure
/// (§6.7 "no branches"): the app stays put and notifies rather than
/// rendering an empty Project view.
fn project_info(repo: &std::path::Path) -> Result<ProjectInfo, String> {
    let branches = git::list_branches(repo).map_err(|err| err.to_string())?;
    if branches.is_empty() {
        return Err(format!(
            "`{}` has no local branches — commit something first",
            repo.display()
        ));
    }
    // The default branch and the working-tree stats are labels and
    // badges: when either read fails, the picker degrades (no `→ base`
    // label, no uncommitted row) rather than refusing to open — the
    // review flow itself still fails loudly when it needs them.
    let default_branch = match git::default_branch_ref(repo) {
        Ok(reference) => Some(git::short_ref(&reference).to_owned()),
        Err(err) => {
            tracing::warn!(
                "cannot resolve the default branch of `{}`: {err}",
                repo.display()
            );
            None
        }
    };
    let working_tree = match git::working_tree_stats(repo) {
        Ok(stats) => stats,
        Err(err) => {
            tracing::warn!(
                "cannot read the working tree of `{}`: {err}",
                repo.display()
            );
            None
        }
    };
    // Remote branches are decoration like the labels above: a failure
    // hides the section rather than blocking the open.
    let remote_branches = git::list_remote_branches(repo).unwrap_or_else(|err| {
        tracing::warn!(
            "cannot list the remote branches of `{}`: {err}",
            repo.display()
        );
        Vec::new()
    });
    Ok(ProjectInfo {
        repo_root: repo.to_path_buf(),
        branches,
        remote_branches,
        current: git::current_branch(repo),
        default_branch,
        working_tree,
    })
}

/// The current fingerprint of a review target (§ watcher): the branch's
/// tip SHA — `Ok(None)` when the branch is gone — or the working tree's
/// shape digest. The same reads the review flow baselines on, so the
/// comparison is apples to apples.
fn repo_fingerprint(
    repo: &std::path::Path,
    target: &ReviewTarget,
) -> Result<Option<String>, String> {
    match target {
        ReviewTarget::Branch { branch } => {
            git::rev_parse_commit(repo, branch).map_err(|err| err.to_string())
        }
        ReviewTarget::WorkingTree => git::working_tree_fingerprint(repo)
            .map(Some)
            .map_err(|err| err.to_string()),
    }
}

/// The observer backed by the UI's progress channel: events ride out
/// unbounded — the review screen drains them — and a gone receiver means
/// the UI moved on. Progress is best-effort, exactly like the worktree
/// cleanup: a failed send never fails the review.
struct MpscObserver(fmpsc::UnboundedSender<SplitEvent>);

impl SplitObserver for MpscObserver {
    fn on_event(&self, event: &SplitEvent) {
        let _ = self.0.unbounded_send(event.clone());
    }
}

/// The review flow (§5.3) for a target, then split. The split stays
/// cache-friendly: reopening the same diff resumes the stored history
/// instead of re-running the pipeline. Any failure comes back as a
/// message. The user's workspace is never touched: a branch review
/// writes nothing outside its temp-directory worktree, and the
/// working-tree review only reads the tree as it stands.
fn review(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    target: &ReviewTarget,
    config: &rediff_core::RediffConfig,
    live: &mut LiveWorktrees,
    progress: fmpsc::UnboundedSender<SplitEvent>,
) -> Result<ReviewResult, String> {
    let (result, _session) =
        review_with_session(runtime, repo, target, config, live, progress, false)?;
    Ok(result)
}

/// Re-run the review flow and re-group the hunks (§6.4): with a comment,
/// the comment bases on the newest iteration — the one the screen shows
/// — joins the conversation, and the LLM corrects its own grouping; the
/// fresh iteration replaces the one on screen. The commented path
/// resumes the cached session: its history seeds the conversation, and
/// the LLM pass runs on it either way.
///
/// Without a comment the split runs fresh — the store is bypassed. The
/// cache would answer an unchanged diff with the very grouping already
/// on screen, and the re-split click would do nothing visible; the
/// reviewer asked for the split to run again. The re-run is the full
/// flow: whatever moved since the last review splits fresh — a tree that
/// changed, commits a branch gained — and the session's worktree is
/// reused.
fn regenerate(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    target: &ReviewTarget,
    config: &rediff_core::RediffConfig,
    comment: Option<String>,
    live: &mut LiveWorktrees,
    progress: fmpsc::UnboundedSender<SplitEvent>,
) -> Result<ReviewResult, String> {
    let (mut result, mut session) = review_with_session(
        runtime,
        repo,
        target,
        config,
        live,
        progress.clone(),
        comment.is_none(),
    )?;
    if let Some(comment) = comment {
        // The comment bases on the iteration on screen — the newest one
        // the session holds.
        let base = session.iterations().len().saturating_sub(1);
        result.iteration = runtime
            .block_on(session.comment_with(&comment, base, Arc::new(MpscObserver(progress))))
            .map_err(|err| err.to_string())?;
    }
    Ok(result)
}

/// The split session the review flow runs: the config, the repo, the LLM
/// client, the results store, and the iteration history it accumulates.
type SplitSession = Splitter<RigClient, DiskCache>;

/// What a review brings to the split, whatever the target: the raw
/// diff, the display patch (§6.4), the repo path the Splitter roots at —
/// the main workspace or the temp worktree — the header breadcrumb, and
/// the fingerprint of the repo state the diff was fetched from (§
/// watcher).
struct ReviewInputs {
    raw: String,
    display_patch: String,
    repo: PathBuf,
    description: ReviewDescription,
    fingerprint: Option<String>,
}

/// The working tree's review inputs (§5.3): the tree against HEAD —
/// staged + unstaged plus the untracked synthesis, exactly what the
/// picker's uncommitted row promises — with the main workspace as the
/// splitter's repo. No worktree: the tree itself is what gets reviewed.
fn working_tree_inputs(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
) -> Result<ReviewInputs, String> {
    // The fingerprint is taken before the fetch: whatever the tree does
    // afterwards, the watcher sees the move against this baseline. A
    // fingerprint that cannot be read leaves the review unwatched rather
    // than failing it — the diff below is the review's substance.
    let fingerprint = match git::working_tree_fingerprint(repo) {
        Ok(fingerprint) => Some(fingerprint),
        Err(err) => {
            tracing::warn!("the working-tree fingerprint could not be read: {err}");
            None
        }
    };
    // The key is computed from the raw diff inside the splitter, so the
    // fetch runs even on a cache hit — the same trade the CLI makes. The
    // context is widened (REVIEW_DIFF_CONTEXT): the viewer folds unchanged
    // lines behind its disclosure buttons, and they need lines to fold.
    let raw = runtime
        .block_on(fetch_diff_with_context(repo, "HEAD", REVIEW_DIFF_CONTEXT))
        .map_err(|err| err.to_string())?;
    // The display patch (§6.4): the same diff with whole-file context.
    // It stays raw text until the split: each chunk's view of it is
    // synthesized per file afterwards. A failure here is not fatal: the
    // chunks' own diffs stand in, with the narrower context they carry.
    let display_patch = match runtime.block_on(fetch_diff_with_context(
        repo,
        "HEAD",
        REVIEW_DISPLAY_CONTEXT,
    )) {
        Ok(patch) => patch,
        Err(err) => {
            tracing::warn!("the display diff could not be fetched: {err}");
            String::new()
        }
    };
    // The breadcrumb names the branch the tree sits on; a detached HEAD
    // simply has none.
    let description = ReviewDescription {
        source: "uncommitted changes".to_owned(),
        comparison: git::current_branch(repo),
    };
    Ok(ReviewInputs {
        raw,
        display_patch,
        repo: repo.to_path_buf(),
        description,
        fingerprint,
    })
}

/// A branch's review inputs (§5.3): resolve the default branch `D`,
/// guard the comparison against the branch sitting on `D` itself, fetch
/// the committed diff (ref-vs-ref) and the display patch (the same
/// range with whole-file context, §6.4), and materialize the branch in
/// a temporary detached worktree — created only once the diff is in
/// hand, so a review that fails before this point leaves nothing behind.
fn branch_inputs(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    branch: &str,
    live: &mut LiveWorktrees,
) -> Result<ReviewInputs, String> {
    // The fingerprint is taken before the fetch: whatever the branch does
    // afterwards — a commit, a rebase, a delete — the watcher sees the
    // move against this baseline. A branch that cannot be read leaves the
    // review unwatched rather than failing it; the diff below is the
    // review's substance.
    let fingerprint = match git::rev_parse_commit(repo, branch) {
        Ok(fingerprint) => fingerprint,
        Err(err) => {
            tracing::warn!("the fingerprint of `{branch}` could not be read: {err}");
            None
        }
    };
    let default_ref = git::default_branch_ref(repo)
        .map_err(|err| format!("cannot resolve the default branch: {err}"))?;
    // The branching point guards the self-comparison — a branch sitting
    // on the default branch has no committed diff against itself — and
    // feeds the breadcrumb. The diff itself is the three-dot range; git
    // resolves the merge-base on its own.
    let merge_base = git::merge_base(repo, branch, &default_ref).map_err(|err| {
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
    // same hardened fetch — with whole-file context. A failure here is
    // not fatal: the chunks' own diffs stand in, with the narrower
    // context they carry.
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

    // The worktree: the branch's tip materialized under the temp
    // directory, so routing and the LSP servers resolve symbols against
    // exactly the content the diff describes — without checking the
    // branch out over the user's workspace.
    let worktree = ensure_worktree(repo, branch, live)?;
    let description = branch_description(branch, &default_ref, &merge_base);
    Ok(ReviewInputs {
        raw,
        display_patch,
        repo: worktree,
        description,
        fingerprint,
    })
}

/// The breadcrumb for a branch review: `branch → base @ merge-base`,
/// the SHA abbreviated the way git abbreviates them by default.
fn branch_description(branch: &str, default_ref: &str, merge_base: &str) -> ReviewDescription {
    ReviewDescription {
        source: branch.to_owned(),
        comparison: Some(format!(
            "{} @ {}",
            git::short_ref(default_ref),
            &merge_base[..merge_base.len().min(7)],
        )),
    }
}

/// The review flow itself, keeping the split session alive: [`review`]
/// drops it; [`regenerate`] comments on it. The target picks the input
/// fetch — the working tree or the branch's worktree — and hands the
/// shared tail its repo path and breadcrumb. `fresh` runs the pipeline
/// regardless of the store: a deliberate re-split wants the split to run,
/// a reopen wants the cache's shortcut.
fn review_with_session(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    target: &ReviewTarget,
    config: &rediff_core::RediffConfig,
    live: &mut LiveWorktrees,
    progress: fmpsc::UnboundedSender<SplitEvent>,
    fresh: bool,
) -> Result<(ReviewResult, SplitSession), String> {
    let ReviewInputs {
        raw,
        display_patch,
        repo: splitter_repo,
        description,
        fingerprint,
    } = match target {
        ReviewTarget::WorkingTree => working_tree_inputs(runtime, repo)?,
        ReviewTarget::Branch { branch } => branch_inputs(runtime, repo, branch, live)?,
    };

    let client = RigClient::new(&config.llm);
    let mut splitter = Splitter::new(config.clone(), splitter_repo, client, DiskCache);
    let observer: Arc<dyn SplitObserver> = Arc::new(MpscObserver(progress));
    // Each branch blocks the worker thread and answers with the session's
    // newest iteration; the two futures have their own types, so the
    // choice is made before the blocking call.
    let iteration = if fresh {
        runtime
            .block_on(splitter.split_fresh_with(&raw, observer))
            .map_err(|err| err.to_string())?
    } else {
        runtime
            .block_on(splitter.split_with(&raw, observer))
            .map_err(|err| err.to_string())?
    };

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
            description,
            fingerprint,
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

    /// A git invocation for test setup: identity env set, and the
    /// machine's global/system gitconfig kept out (it can inject e.g.
    /// `commit.gpgsign`), failure panics with git's stderr.
    fn run_git(repo: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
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
    fn repo_with_branches() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path();
        run_git(repo, &["init", "--initial-branch=main", "."]);
        run_git(repo, &["commit", "--allow-empty", "-m", "initial"]);
        run_git(repo, &["branch", "feature"]);
        dir
    }

    /// Switch the main workspace's branch with raw git — fixtures may;
    /// the app never does.
    fn raw_checkout(repo: &std::path::Path, branch: &str) {
        run_git(repo, &["checkout", "-q", branch]);
    }

    /// A current-thread runtime for the input fetchers — the worker's own
    /// shape, minus the thread.
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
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

    #[test]
    fn working_tree_inputs_review_the_tree_in_place() {
        let dir = repo_with_branches();
        let repo = dir.path();
        // An uncommitted change for the diff to carry.
        std::fs::write(repo.join("loose.txt"), "wip\n").expect("write");

        let inputs = working_tree_inputs(&runtime(), repo).expect("inputs");

        assert!(inputs.raw.contains("+wip"), "the tree rides in");
        assert_eq!(inputs.repo, repo, "the main workspace, not a worktree");
        assert_eq!(inputs.description.source, "uncommitted changes");
        assert_eq!(inputs.description.comparison.as_deref(), Some("main"));
        // The fingerprint baselines on the tree as it stands (§ watcher).
        let expected = git::working_tree_fingerprint(repo).expect("fingerprint");
        assert_eq!(inputs.fingerprint.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn the_branch_fingerprint_tracks_the_tip() {
        let dir = repo_with_branches();
        let repo = dir.path();
        // Give `feature` a commit of its own.
        raw_checkout(repo, "feature");
        std::fs::write(repo.join("feature.txt"), "mine\n").expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "feature work"]);
        raw_checkout(repo, "main");

        let mut live: LiveWorktrees = Vec::new();
        let inputs = branch_inputs(&runtime(), repo, "feature", &mut live).expect("inputs");
        let tip = git::rev_parse_commit(repo, "feature")
            .expect("git runs")
            .expect("the tip");
        assert_eq!(inputs.fingerprint.as_deref(), Some(tip.as_str()));

        // The branch gains a commit outside the app: the next review's
        // fingerprint moves with the tip — the watcher's signal (§ watcher).
        raw_checkout(repo, "feature");
        std::fs::write(repo.join("more.txt"), "more\n").expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "more work"]);
        raw_checkout(repo, "main");

        let moved = branch_inputs(&runtime(), repo, "feature", &mut live).expect("inputs");
        assert_ne!(moved.fingerprint, inputs.fingerprint);

        clear_worktrees(&mut live);
    }

    #[test]
    fn branch_inputs_materialize_the_worktree_and_describe_the_comparison() {
        let dir = repo_with_branches();
        let repo = dir.path();
        // Give `feature` a commit of its own to review.
        raw_checkout(repo, "feature");
        std::fs::write(repo.join("feature.txt"), "mine\n").expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "feature work"]);
        raw_checkout(repo, "main");

        let mut live: LiveWorktrees = Vec::new();
        let inputs = branch_inputs(&runtime(), repo, "feature", &mut live).expect("inputs");

        assert!(inputs.raw.contains("feature.txt"));
        assert!(inputs.repo.is_dir());
        assert_eq!(
            inputs.repo.parent(),
            Some(std::env::temp_dir().as_path()),
            "the worktree lives under the temp dir"
        );
        assert_eq!(live.len(), 1);
        assert_eq!(inputs.description.source, "feature");
        let comparison = inputs.description.comparison.expect("a comparison");
        assert!(comparison.starts_with("main @ "), "{comparison}");

        clear_worktrees(&mut live);
    }

    #[test]
    fn branch_inputs_review_a_remote_ref_like_any_branch() {
        // An origin repository: `main` with a base commit, `topic`
        // branching with a commit of its own.
        let origin = tempfile::tempdir().expect("tempdir");
        let origin_repo = origin.path();
        run_git(origin_repo, &["init", "--initial-branch=main", "."]);
        std::fs::write(origin_repo.join("base.txt"), "b\n").expect("write");
        run_git(origin_repo, &["add", "-A"]);
        run_git(origin_repo, &["commit", "-qm", "origin base"]);
        run_git(origin_repo, &["checkout", "-qb", "topic"]);
        std::fs::write(origin_repo.join("topic.txt"), "t\n").expect("write");
        run_git(origin_repo, &["add", "-A"]);
        run_git(origin_repo, &["commit", "-qm", "topic work"]);

        // A fresh clone with `main` checked out: the remote refs in
        // place, no local twin for `topic` — the state in which the
        // picker would offer `origin/topic` for review.
        let work = tempfile::tempdir().expect("tempdir");
        let repo = work.path();
        run_git(
            repo,
            &[
                "clone",
                "-q",
                "-b",
                "main",
                origin_repo.to_str().expect("utf8 path"),
                ".",
            ],
        );

        // A remote ref flows through the whole branch path unchanged:
        // the worktree materializes its tip, the diff runs against the
        // local default branch, and the breadcrumb names it by its
        // short name.
        let mut live: LiveWorktrees = Vec::new();
        let inputs = branch_inputs(&runtime(), repo, "origin/topic", &mut live).expect("inputs");

        assert!(inputs.raw.contains("topic.txt"));
        assert!(inputs.repo.is_dir());
        assert_eq!(inputs.description.source, "origin/topic");
        let comparison = inputs.description.comparison.expect("a comparison");
        assert!(comparison.starts_with("main @ "), "{comparison}");
        // The fingerprint reads the remote ref's tip like any branch (§ watcher).
        let tip = git::rev_parse_commit(repo, "origin/topic")
            .expect("git runs")
            .expect("the tip");
        assert_eq!(inputs.fingerprint.as_deref(), Some(tip.as_str()));

        clear_worktrees(&mut live);
    }

    #[test]
    fn branch_description_names_the_base_and_the_branching_point() {
        let description = branch_description(
            "feature/x",
            "refs/remotes/origin/main",
            "4a2f1c9d8e7f6a5b4c3d2e1f0a9b8c7d6e5f4a3b",
        );
        assert_eq!(description.source, "feature/x");
        assert_eq!(description.comparison.as_deref(), Some("main @ 4a2f1c9"));
    }

    #[test]
    fn project_info_carries_the_picker_labels() {
        let dir = repo_with_branches();
        let repo = dir.path();
        std::fs::write(repo.join("loose.txt"), "wip\n").expect("write");

        let info = project_info(repo).expect("info");
        // Both branches sit on the initial commit: equal dates, so the
        // name tie-break orders them.
        assert_eq!(info.branches, vec!["feature".to_owned(), "main".to_owned()]);
        assert!(info.remote_branches.is_empty(), "no remote here");
        assert_eq!(info.current.as_deref(), Some("main"));
        assert_eq!(info.default_branch.as_deref(), Some("main"));
        assert_eq!(
            info.working_tree,
            Some(git::WorkingTreeStats {
                files: 1,
                added: 0,
                deleted: 0,
            })
        );
    }
}
