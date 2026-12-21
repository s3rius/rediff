//! The review worker: one dedicated OS thread owning the git +
//! split pipeline, with its own tokio runtime.
//!
//! The [`Splitter`](rediff_core::Splitter) futures are deliberately `!Send`,
//! so the session can never live on the GPUI executor's move-across-threads
//! path — it lives here, on one thread, sequentially. The UI sends jobs
//! over a channel; a new job supersedes queued ones (latest wins), and the
//! UI stamps every result with a generation counter, so a slow result for
//! an abandoned branch is simply ignored. A running review can also be
//! cancelled: the dispatch carries a [`CancelToken`], and the review flow
//! is raced against it — the cancel drops whatever the split waits on
//! with the future.
//!
//! One project, two splitters: the *main* one roots at the user's
//! repository and serves staged reviews (`split(None, "HEAD")` — the
//! index against `HEAD`, read from the files as they stand), the *branch*
//! one roots at a detached worktree under the temp directory and serves
//! branch reviews (`split(Some(merge_base), branch)`). Both are built
//! when a project opens and dropped when another project is chosen.
//!
//! Language servers start lazily — the first split that needs them —
//! and only while a diff is being watched: switching targets shuts
//! down the inactive splitter's servers, and leaving the review page
//! shuts down both. The splitters and the worktree themselves live
//! on until the project closes.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};

use futures::channel::mpsc as fmpsc;
use futures::channel::oneshot;
use rediff_core::{
    SplitChunk, Splitter,
    config::RediffConfig,
    git,
    observer::{SplitEvent, SplitObserver},
};
use tokio::sync::watch;

use crate::autodownload::Notice;

/// The repo watcher's polling period: how often each visible
/// page re-reads the git state behind it — the branch list on the project
/// page, the reviewed target's fingerprint on the review page. Five
/// seconds is fast enough to feel live, slow enough to stay out of the
/// way of real work: every poll is a handful of git reads on the worker
/// thread.
pub const REPO_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// The display context every split carries is already whole-file
/// (`--unified=1000000` in the core), so no widening is needed here.
/// Groupings that fail validation are retried this many times before
/// the core repairs them mechanically.
const MAX_SPLIT_ATTEMPTS: usize = 3;

/// What the UI learns about a project once its git state is known.
/// The watcher compares fresh reads against the state the picker was
/// built from, so every field takes part in the equality.
#[derive(Clone, PartialEq, Eq)]
pub struct ProjectInfo {
    pub repo_root: PathBuf,
    /// Local branches, most recent commit first.
    pub branches: Vec<String>,
    /// The remote-tracking branches (`origin/feature-x`), most recent
    /// commit first — they reflect the last fetch, the app never
    /// fetches on the user's behalf. Empty without remotes.
    pub remote_branches: Vec<String>,
    /// The checked-out branch, `None` on a detached HEAD.
    pub current: Option<String>,
    /// The resolved default branch as a display name (`main`) — what
    /// every branch review compares against. `None` when the heuristic
    /// finds nothing: branch rows then carry no `→ base` label.
    pub default_branch: Option<String>,
    /// The staged state (index vs `HEAD`), `None` when the index is
    /// clean — the picker hides the staged row then.
    pub working_tree: Option<git::WorkingTreeStats>,
}

/// What a review session reviews. A `PullRequest` variant slots
/// in when the GitHub integration lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewTarget {
    /// The staged changes: the index against `HEAD`, in the main
    /// workspace — no worktree, the tree itself is what gets reviewed.
    WorkingTree,
    /// A branch's committed diff against the default branch,
    /// materialized in a temporary detached worktree.
    Branch { branch: String },
}

/// What the review header names: `source` is what is reviewed —
/// a branch, or the staged changes — and `comparison` what it is
/// weighed against when there is one: `main @ 4a2f1c9` for a branch
/// review, the branch the tree sits on for a staged review.
#[derive(Debug, Clone)]
pub struct ReviewDescription {
    pub source: String,
    pub comparison: Option<String>,
}

/// One dispatch's cancel handle: the screen holds it for the whole
/// flight, the worker races the review flow against it. A watch
/// channel — the standing value wins — so a cancel that lands before
/// the worker gets there still aborts the split, and firing twice is
/// simply cancelled twice.
#[derive(Clone)]
pub struct CancelToken {
    tx: watch::Sender<bool>,
    rx: watch::Receiver<bool>,
}

impl CancelToken {
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self { tx, rx }
    }

    /// Fire the cancel — from any thread, any number of times. A send
    /// failure means every receiver is gone: nobody left to abort for.
    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    /// Whether the cancel has fired. Test-only: production code waits
    /// on [`wait_cancelled`](Self::wait_cancelled) instead of peeking.
    #[cfg(test)]
    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    /// Wait until the cancel fires. The standing value counts: a cancel
    /// that landed before this await began still completes it — the
    /// race never sleeps through an already-fired cancel.
    pub async fn wait_cancelled(&self) {
        let mut rx = self.rx.clone();
        // `wait_for` consults the standing value before it waits, and
        // the job holds a sender, so the channel cannot close under it.
        let _ = rx.wait_for(|cancelled| *cancelled).await;
    }
}

/// A unit of work for the worker thread. The UI stamps its own
/// generation counter on the outcomes it awaits — a result for a
/// superseded generation is simply ignored there; the worker needs no
/// copy of it.
pub enum Job {
    /// Resolve `folder` to its repository root, list its branches,
    /// and build the project's two splitters. The previous project,
    /// if any, is torn down once the new session stands.
    OpenProject {
        folder: PathBuf,
        config: RediffConfig,
        reply: oneshot::Sender<Outcome>,
    },
    /// The loaded config changed in Settings: rebuild both splitters
    /// on their existing repos with the new config. Fire-and-forget.
    Reconfigure { config: RediffConfig },
    /// Re-read the branch list and the current marker (the tree may have
    /// moved outside the app since the last read).
    RefreshBranches {
        repo: PathBuf,
        reply: oneshot::Sender<Outcome>,
    },
    /// The repo watcher's fingerprint query: the target's current git
    /// state — the branch's tip SHA or the staged state's digest —
    /// which the review page compares against the fingerprint its split
    /// ran on. `Ok(None)` means the branch is gone; an `Err` means git
    /// itself failed and the watcher stays quiet this tick rather than
    /// cry wolf.
    RepoFingerprint {
        repo: PathBuf,
        target: ReviewTarget,
        reply: oneshot::Sender<Outcome>,
    },
    /// The full review flow for a target: resolve its refs, ensure
    /// the language servers it needs, shut down the other splitter's
    /// servers, and split. `progress` carries the split's events out
    /// to the UI; `notices` carries the auto-download's install
    /// notices — both ride out unbounded, the review screen drains
    /// them. `cancel` aborts the flow when the reviewer cancels it.
    Review {
        target: ReviewTarget,
        reply: oneshot::Sender<Outcome>,
        progress: fmpsc::UnboundedSender<SplitEvent>,
        notices: fmpsc::UnboundedSender<Notice>,
        cancel: CancelToken,
    },
    /// Re-run the review flow for `target`, steered by an optional
    /// reviewer comment: the comment rides with a fresh split of the
    /// target's diff (no history carries over between splits).
    /// Replies exactly like a Review.
    Regenerate {
        target: ReviewTarget,
        comment: Option<String>,
        reply: oneshot::Sender<Outcome>,
        progress: fmpsc::UnboundedSender<SplitEvent>,
        notices: fmpsc::UnboundedSender<Notice>,
        cancel: CancelToken,
    },
    /// The review page went away: stop every language server. The
    /// splitters and the worktree stay — only the diff was being
    /// watched, and watching is what the servers were for.
    /// Fire-and-forget.
    StopLsp,
}

impl Job {
    /// What the drain weighs: a user-initiated job — the kind a waiting
    /// screen blocks on — never drops behind a watcher's poll, and a
    /// watcher's poll never drops one. Within one class the latest job
    /// wins, as before.
    const fn priority(&self) -> u8 {
        match self {
            Self::OpenProject { .. } | Self::Review { .. } | Self::Regenerate { .. } => 2,
            Self::Reconfigure { .. } | Self::StopLsp => 1,
            Self::RefreshBranches { .. } | Self::RepoFingerprint { .. } => 0,
        }
    }

    /// The job's class, for the log line — what ran, nothing more.
    const fn label(&self) -> &'static str {
        match self {
            Self::OpenProject { .. } => "open-project",
            Self::Reconfigure { .. } => "reconfigure",
            Self::RefreshBranches { .. } => "refresh-branches",
            Self::RepoFingerprint { .. } => "repo-fingerprint",
            Self::Review { .. } => "review",
            Self::Regenerate { .. } => "regenerate",
            Self::StopLsp => "stop-lsp",
        }
    }
}

/// One project's splitting session: the main repo and its detached
/// `/tmp` worktree, with one splitter rooted at each. The splitters
/// are built at project open; their language servers start on the
/// first split that needs them and stop when the diff is left.
struct ProjectSession {
    repo: PathBuf,
    worktree: PathBuf,
    config: RediffConfig,
    main: Splitter,
    branch: Splitter,
}

/// A finished review: the split chunks, the header breadcrumb, and
/// the fingerprint of the repo state the diff was fetched from.
pub struct ReviewResult {
    pub chunks: Vec<SplitChunk>,
    pub description: ReviewDescription,
    /// The branch's tip SHA or the staged state's digest. `None` when
    /// the fingerprint could not be determined — the watcher stays
    /// quiet for such reviews.
    pub fingerprint: Option<String>,
}

/// What comes back. Every failure path is a string — the UI surfaces it
/// verbatim as a copyable notification.
pub enum Outcome {
    Project(Result<ProjectInfo, String>),
    Review(Result<ReviewResult, String>),
    /// The watcher's fingerprint answer: `Ok(None)` is a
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

/// The worker loop: receive a job, drain the inbox down to one job
/// (latest wins within a priority class), run it, reply. A single
/// sequential thread means two rapid branch clicks can never interleave
/// their review flows — and the LSP shutdowns ride the same
/// serialization.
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

    let mut session: Option<ProjectSession> = None;

    while let Ok(job) = rx.recv() {
        // Drain the inbox down to one job — but not simply the latest:
        // the highest-priority queued job runs, the latest of its class
        // (see [`Job::priority`]). Their oneshot replies drop with the
        // jobs: a watcher's dropped reply costs one skipped tick, a
        // dropped user job surfaces as the screen's retry pane.
        let mut job = job;
        while let Ok(next) = rx.try_recv() {
            if next.priority() >= job.priority() {
                job = next;
            }
        }
        tracing::debug!("running {}", job.label());
        // The job is consumed: every branch takes its reply sender out and
        // answers it. A dropped sender resolves the UI side to "no
        // outcome", which the generation guard ignores.
        match job {
            Job::OpenProject {
                folder,
                config,
                reply,
            } => {
                let _ = reply.send(open_project(&runtime, &mut session, &folder, config));
            }
            Job::Reconfigure { config } => reconfigure(&runtime, &mut session, config),
            Job::RefreshBranches { repo, reply } => {
                let _ = reply.send(Outcome::Project(project_info(&repo)));
            }
            Job::RepoFingerprint {
                repo,
                target,
                reply,
            } => {
                let _ = reply.send(Outcome::Fingerprint(repo_fingerprint(&repo, &target)));
            }
            Job::Review {
                target,
                reply,
                progress,
                notices,
                cancel,
            } => {
                let outcome = session.as_mut().map_or_else(
                    || Outcome::Review(Err("no project is open".to_owned())),
                    |session| {
                        Outcome::Review(runtime.block_on(review_cancellable(
                            &cancel,
                            review(session, &target, None, progress, &notices),
                        )))
                    },
                );
                let _ = reply.send(outcome);
            }
            Job::Regenerate {
                target,
                comment,
                reply,
                progress,
                notices,
                cancel,
            } => {
                let outcome = session.as_mut().map_or_else(
                    || Outcome::Review(Err("no project is open".to_owned())),
                    |session| {
                        Outcome::Review(runtime.block_on(review_cancellable(
                            &cancel,
                            review(session, &target, comment.as_deref(), progress, &notices),
                        )))
                    },
                );
                let _ = reply.send(outcome);
            }
            Job::StopLsp => stop_lsp(&runtime, &mut session),
        }
    }
    // Shutdown: the channel closed — stop the servers and drop the
    // worktree. Best-effort like all cleanup.
    if let Some(session) = session.take() {
        teardown_session(&runtime, session);
    }
}

/// Open `folder` as the new project: resolve it, list its branches,
/// and build its two splitters. The previous session is torn down
/// only once the new one stands, so a failed open leaves the old
/// project usable.
fn open_project(
    runtime: &tokio::runtime::Runtime,
    session: &mut Option<ProjectSession>,
    folder: &std::path::Path,
    config: RediffConfig,
) -> Outcome {
    // repo_root doubles as the "is this a git repository?" check: its
    // failure is exactly the not-a-repo notification.
    let repo = match git::repo_root(folder) {
        Ok(repo) => repo,
        Err(err) => {
            return Outcome::Project(Err(format!(
                "`{}` is not a git repository ({err})",
                folder.display()
            )));
        }
    };
    let info = match project_info(&repo) {
        Ok(info) => info,
        Err(err) => return Outcome::Project(Err(err)),
    };
    // The previous session's worktree is pruned only when there is
    // nothing live to protect — a fresh session's worktree is about
    // to be created, and the prune keys on every temp rediff worktree.
    if session.is_none()
        && let Err(err) = git::prune_temp_worktrees(&repo)
    {
        tracing::warn!(
            "could not prune stale rediff worktrees of `{}`: {err}",
            repo.display()
        );
    }
    let worktree = match git::worktree_add_detached(&repo, "HEAD") {
        Ok(worktree) => worktree,
        Err(err) => return Outcome::Project(Err(err.to_string())),
    };
    let built = ProjectSession {
        main: Splitter::new(&repo.clone(), config.clone()),
        branch: Splitter::new(&worktree.clone(), config.clone()),
        repo,
        worktree,
        config,
    };
    if let Some(old) = session.take() {
        teardown_session(runtime, old);
    }
    *session = Some(built);
    Outcome::Project(Ok(info))
}

/// The loaded config changed: rebuild both splitters on their
/// existing repos with it. The servers restart lazily on the next
/// split. Fire-and-forget — the Settings save already reported its
/// own outcome.
fn reconfigure(
    runtime: &tokio::runtime::Runtime,
    session: &mut Option<ProjectSession>,
    config: RediffConfig,
) {
    let Some(session) = session.as_mut() else {
        return;
    };
    runtime.block_on(async {
        session.main.lsp().shutdown().await;
        session.branch.lsp().shutdown().await;
    });
    session.main = Splitter::new(&session.repo.clone(), config.clone());
    session.branch = Splitter::new(&session.worktree.clone(), config);
}

/// Stop every language server the session's splitters started. The
/// splitters and the worktree stay — only the diff was being watched.
fn stop_lsp(runtime: &tokio::runtime::Runtime, session: &mut Option<ProjectSession>) {
    let Some(session) = session.as_mut() else {
        return;
    };
    runtime.block_on(async {
        session.main.lsp().shutdown().await;
        session.branch.lsp().shutdown().await;
    });
}

/// Tear a session down: stop its servers, remove its worktree, drop
/// the splitters. Best-effort by contract — a failed removal leaves
/// the directory to the prune at the next first open.
fn teardown_session(runtime: &tokio::runtime::Runtime, mut session: ProjectSession) {
    runtime.block_on(async {
        session.main.lsp().shutdown().await;
        session.branch.lsp().shutdown().await;
    });
    if let Err(err) = git::worktree_remove(&session.repo, &session.worktree) {
        tracing::warn!(
            "could not remove worktree `{}`: {err}",
            session.worktree.display()
        );
    }
}

/// Branch list + current marker + staged state for an already-resolved
/// repo root. An empty branch list is a failure: the app stays put and
/// notifies rather than rendering an empty Project view.
fn project_info(repo: &std::path::Path) -> Result<ProjectInfo, String> {
    let branches = git::list_branches(repo, false).map_err(|err| err.to_string())?;
    if branches.is_empty() {
        return Err(format!(
            "`{}` has no local branches — commit something first",
            repo.display()
        ));
    }
    // The default branch and the staged state are labels and badges:
    // when either read fails, the picker degrades (no `→ base`
    // label, no staged row) rather than refusing to open — the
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
                "cannot read the staged state of `{}`: {err}",
                repo.display()
            );
            None
        }
    };
    // Remote branches are decoration like the labels above: a failure
    // hides the section rather than blocking the open.
    let remote_branches = git::list_branches(repo, true).unwrap_or_else(|err| {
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

/// The current fingerprint of a review target: the branch's tip SHA —
/// `Ok(None)` when the branch does not exist — or the staged state's
/// digest. The same reads the review flow baselines on, so the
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
/// the UI moved on. Progress is best-effort: a failed send never fails
/// the review.
struct MpscObserver(fmpsc::UnboundedSender<SplitEvent>);

impl SplitObserver for MpscObserver {
    fn on_event(&self, event: &SplitEvent) {
        let _ = self.0.unbounded_send(event.clone());
    }
}

/// The refs, the fingerprint baseline, and the breadcrumb for `target`.
///
/// The fingerprint is taken before the split: whatever the repo does
/// afterwards, the watcher sees the move against this baseline. A
/// fingerprint that cannot be read leaves the review unwatched rather
/// than failing it — the split is its substance.
fn review_refs(
    repo: &std::path::Path,
    target: &ReviewTarget,
) -> Result<(Option<String>, String, Option<String>, ReviewDescription), String> {
    match target {
        ReviewTarget::Branch { branch } => {
            let default_ref = git::default_branch_ref(repo)
                .map_err(|err| format!("cannot resolve the default branch: {err}"))?;
            let merge_base = git::merge_base(repo, branch, &default_ref).map_err(|err| {
                format!(
                    "cannot find the branching point between `{branch}` and `{default_ref}`: {err}"
                )
            })?;
            let fingerprint = match git::rev_parse_commit(repo, branch) {
                Ok(fingerprint) => fingerprint,
                Err(err) => {
                    tracing::warn!("the fingerprint of `{branch}` could not be read: {err}");
                    None
                }
            };
            Ok((
                Some(merge_base.clone()),
                branch.clone(),
                fingerprint,
                branch_description(branch, &default_ref, &merge_base),
            ))
        }
        ReviewTarget::WorkingTree => {
            let fingerprint = match git::working_tree_fingerprint(repo) {
                Ok(fingerprint) => Some(fingerprint),
                Err(err) => {
                    tracing::warn!("the staged fingerprint could not be read: {err}");
                    None
                }
            };
            Ok((
                None,
                "HEAD".to_owned(),
                fingerprint,
                ReviewDescription {
                    source: "staged changes".to_owned(),
                    comparison: git::current_branch(repo),
                },
            ))
        }
    }
}

/// The review flow raced against the dispatch's cancel token: whatever
/// the split waits on — the diff fetch, a language server, the model —
/// drops with the future the moment the reviewer cancels, and the job
/// answers as cancelled instead. The worker thread is free for the next
/// job either way.
async fn review_cancellable(
    cancel: &CancelToken,
    flow: impl std::future::Future<Output = Result<ReviewResult, String>>,
) -> Result<ReviewResult, String> {
    // Biased, cancel first: a fired cancel wins over a flow completing
    // in the same instant — the reviewer's intent stands, and the
    // result it would have landed is discarded by the page's guards
    // anyway.
    tokio::select! {
        biased;
        () = cancel.wait_cancelled() => Err("the split was cancelled".to_owned()),
        result = flow => result,
    }
}

/// The review flow for a target, optionally steered by a reviewer
/// comment. The target picks the splitter and the refs: staged
/// reviews run on the main splitter (`None` → `HEAD`, the index),
/// branch reviews on the worktree splitter (`merge_base` → branch).
///
/// Before splitting, the other splitter's servers are stopped and
/// the language servers this diff needs are ensured — a config
/// rewrite rebuilds both splitters on their existing repos.
async fn review(
    session: &mut ProjectSession,
    target: &ReviewTarget,
    comment: Option<&str>,
    progress: fmpsc::UnboundedSender<SplitEvent>,
    notices: &fmpsc::UnboundedSender<Notice>,
) -> Result<ReviewResult, String> {
    // The refs, fingerprint baseline, and breadcrumb for the target.
    let (from_ref, to_ref, fingerprint, description) = review_refs(&session.repo, target)?;

    // Only the splitter this review runs on is watched: stop the
    // other's servers before the split starts any of its own.
    match target {
        ReviewTarget::Branch { .. } => session.main.lsp().shutdown().await,
        ReviewTarget::WorkingTree => session.branch.lsp().shutdown().await,
    }

    // The servers this review needs: installed where missing, and
    // the config rewritten to point at the managed copies. A rewrite
    // rebuilds both splitters — one config shape for the project —
    // which is also what drops the just-stopped servers' state.
    let mut config = session.config.clone();
    let file_names = git::diff_file_names(&session.repo, from_ref.as_deref(), &to_ref)
        .unwrap_or_else(|err| {
            tracing::warn!("the changed-file scan failed: {err}");
            Vec::new()
        });
    crate::autodownload::ensure_for_diff(&mut config, &file_names, notices).await;
    if cmds_changed(&session.config, &config) {
        session.main.lsp().shutdown().await;
        session.branch.lsp().shutdown().await;
        session.main = Splitter::new(&session.repo.clone(), config.clone());
        session.branch = Splitter::new(&session.worktree.clone(), config.clone());
        session.config = config;
    }

    let observer = MpscObserver(progress);
    let splitter = match target {
        ReviewTarget::Branch { .. } => &mut session.branch,
        ReviewTarget::WorkingTree => &mut session.main,
    };
    let chunks = match comment {
        Some(comment) => {
            splitter
                .split_with_comment(
                    from_ref.as_deref(),
                    &to_ref,
                    MAX_SPLIT_ATTEMPTS,
                    comment,
                    Some(&observer),
                )
                .await
        }
        None => {
            splitter
                .split(
                    from_ref.as_deref(),
                    &to_ref,
                    MAX_SPLIT_ATTEMPTS,
                    Some(&observer),
                )
                .await
        }
    }
    .map_err(|err| err.to_string())?;

    Ok(ReviewResult {
        chunks,
        description,
        fingerprint,
    })
}

/// Whether auto-download rewrote any server's `cmd` — the only part
/// of the config a rebuild needs to see.
fn cmds_changed(old: &RediffConfig, new: &RediffConfig) -> bool {
    old.lsp.len() != new.lsp.len()
        || old
            .lsp
            .iter()
            .any(|(name, entry)| new.lsp.get(name).is_none_or(|other| other.cmd != entry.cmd))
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use secrecy::SecretString;

    use super::*;
    use crate::testutil::{raw_checkout, repo_with_branches, run_git};
    use rediff_core::config::{LLMApiType, LLMConfig, LspTimeouts};

    /// A current-thread runtime for the session tests — the worker's
    /// own shape, minus the thread.
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    /// A config whose LLM is unreachable: mechanical-only diffs never
    /// prompt the model, so the session tests need no network.
    fn dummy_config() -> RediffConfig {
        RediffConfig {
            llm: LLMConfig {
                api_type: LLMApiType::OpenAI,
                base_url: "http://127.0.0.1:9/v1".to_owned(),
                reasoning: rig::completion::Effort::Low,
                api_key: SecretString::from("test-key"),
                model: "test-model".to_owned(),
                temperature: None,
            },
            lsp: HashMap::new(),
            lsp_timeouts: LspTimeouts::default(),
        }
    }

    fn open(dir: &std::path::Path) -> ProjectSession {
        let mut session: Option<ProjectSession> = None;
        match open_project(&runtime(), &mut session, dir, dummy_config()) {
            Outcome::Project(Ok(_)) => session.expect("a session was built"),
            Outcome::Project(Err(err)) => panic!("open failed: {err}"),
            _ => panic!("unexpected outcome"),
        }
    }

    #[test]
    fn opening_a_project_builds_two_splitters_on_a_temp_worktree() {
        let dir = repo_with_branches();
        let session = open(dir.path());
        assert_eq!(session.repo(), dir.path().to_string_lossy());
        assert!(session.worktree.is_dir(), "the worktree materialized");
        assert_eq!(
            session.worktree.parent(),
            Some(std::env::temp_dir().as_path()),
            "the worktree lives under the temp dir"
        );
        let worktree = session.worktree.clone();
        teardown_session(&runtime(), session);
        // Teardown drops the worktree; the main repo is untouched.
        assert!(!worktree.exists());
    }

    #[test]
    fn a_staged_binary_file_reviews_mechanically_without_the_model() {
        let dir = repo_with_branches();
        let repo = dir.path();
        std::fs::write(repo.join("blob.bin"), [0u8, 1, 2, 3]).expect("write");
        run_git(repo, &["add", "blob.bin"]);

        let mut session = open(repo);
        let (progress_tx, _progress_rx) = fmpsc::unbounded::<SplitEvent>();
        let (notices_tx, _notices_rx) = fmpsc::unbounded::<Notice>();
        let result = runtime()
            .block_on(review(
                &mut session,
                &ReviewTarget::WorkingTree,
                None,
                progress_tx,
                &notices_tx,
            ))
            .expect("staged review");
        assert_eq!(result.chunks.len(), 1);
        assert_eq!(result.chunks[0].title, "Non-code changes");
        assert!(
            result.chunks[0].diff.contains("blob.bin"),
            "{}",
            result.chunks[0].diff
        );
        assert_eq!(result.description.source, "staged changes");

        // Leaving the viewer stops the servers but keeps the session
        // and its worktree; teardown is a separate step.
        let mut held = Some(session);
        stop_lsp(&runtime(), &mut held);
        assert!(held.as_ref().is_some_and(|s| s.worktree.is_dir()));
        teardown_session(&runtime(), held.take().expect("session"));
    }

    #[test]
    fn a_branch_with_a_binary_commit_reviews_mechanically() {
        let dir = repo_with_branches();
        let repo = dir.path();
        raw_checkout(repo, "feature");
        std::fs::write(repo.join("blob.bin"), [0u8, 1, 2, 3]).expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "feature blob"]);
        raw_checkout(repo, "main");

        let mut session = open(repo);
        let (progress_tx, _progress_rx) = fmpsc::unbounded::<SplitEvent>();
        let (notices_tx, _notices_rx) = fmpsc::unbounded::<Notice>();
        let result = runtime()
            .block_on(review(
                &mut session,
                &ReviewTarget::Branch {
                    branch: "feature".to_owned(),
                },
                None,
                progress_tx,
                &notices_tx,
            ))
            .expect("branch review");
        assert_eq!(result.chunks.len(), 1);
        assert!(
            result.chunks[0].diff.contains("blob.bin"),
            "{}",
            result.chunks[0].diff
        );
        assert_eq!(result.description.source, "feature");
        let comparison = result.description.comparison.expect("a comparison");
        assert!(comparison.starts_with("main @ "), "{comparison}");

        teardown_session(&runtime(), session);
    }

    #[test]
    fn the_branch_fingerprint_tracks_the_tip() {
        let dir = repo_with_branches();
        let repo = dir.path();
        let first = repo_fingerprint(
            repo,
            &ReviewTarget::Branch {
                branch: "feature".to_owned(),
            },
        )
        .expect("fingerprint")
        .expect("tip");
        assert_eq!(first.len(), 40, "a sha1");

        raw_checkout(repo, "feature");
        std::fs::write(repo.join("feature.txt"), "mine\n").expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "feature work"]);
        raw_checkout(repo, "main");

        let moved = repo_fingerprint(
            repo,
            &ReviewTarget::Branch {
                branch: "feature".to_owned(),
            },
        )
        .expect("fingerprint")
        .expect("tip");
        assert_ne!(moved, first);
    }

    #[test]
    fn the_staged_fingerprint_moves_only_with_the_index() {
        let dir = repo_with_branches();
        let repo = dir.path();
        let stable = repo_fingerprint(repo, &ReviewTarget::WorkingTree)
            .expect("fingerprint")
            .expect("digest");
        // An unstaged untracked file does not move it.
        std::fs::write(repo.join("loose.txt"), "wip\n").expect("write");
        assert_eq!(
            repo_fingerprint(repo, &ReviewTarget::WorkingTree)
                .expect("fingerprint")
                .expect("digest"),
            stable
        );
        // Staging it does.
        run_git(repo, &["add", "loose.txt"]);
        assert_ne!(
            repo_fingerprint(repo, &ReviewTarget::WorkingTree)
                .expect("fingerprint")
                .expect("digest"),
            stable
        );
    }

    #[test]
    fn project_info_carries_the_picker_labels() {
        let dir = repo_with_branches();
        let repo = dir.path();
        std::fs::write(repo.join("loose.txt"), "wip\n").expect("write");
        run_git(repo, &["add", "loose.txt"]);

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
                added: 1,
                deleted: 0,
            })
        );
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

    /// A review result stub for the race tests: the flow's own outcome
    /// never matters — only which side of the race wins.
    fn stub_result() -> ReviewResult {
        ReviewResult {
            chunks: Vec::new(),
            description: ReviewDescription {
                source: String::new(),
                comparison: None,
            },
            fingerprint: None,
        }
    }

    /// The cancel that lands before the race even starts still aborts
    /// the flow: the watch channel's standing value is what the wait
    /// consults first — no wake-up is lost to the ordering.
    #[tokio::test]
    async fn a_cancel_fired_before_the_race_lands_still_aborts() {
        let cancel = CancelToken::new();
        cancel.cancel();
        let result = review_cancellable(&cancel, async { Ok(stub_result()) }).await;
        assert!(result.is_err(), "the fired cancel aborts the flow");
    }

    /// No cancel: the flow's own result lands untouched.
    #[tokio::test]
    async fn a_flow_that_completes_first_lands_its_result() {
        let cancel = CancelToken::new();
        let result = review_cancellable(&cancel, async { Ok(stub_result()) }).await;
        assert!(
            result.is_ok(),
            "the completed flow wins when no cancel fired"
        );
    }

    /// The cancel mid-flight: the flow parks on a gate that would
    /// complete it — the fired cancel must drop it instead, so the
    /// gate's send finds its receiver gone and the race answers as
    /// cancelled.
    #[tokio::test]
    async fn a_cancel_mid_flight_aborts_a_waiting_flow() {
        let cancel = CancelToken::new();
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
        let race = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                review_cancellable(&cancel, async move {
                    let _ = gate_rx.await;
                    Ok(stub_result())
                })
                .await
            })
        };
        // Let the race park on the flow's await before the cancel.
        tokio::task::yield_now().await;
        cancel.cancel();
        let _ = gate_tx.send(());
        let result = race.await.expect("the race finished");
        assert!(result.is_err(), "the mid-flight cancel aborts the split");
    }

    impl ProjectSession {
        /// The main-repo splitter's root, for tests: the path the
        /// session was opened on.
        fn repo(&self) -> String {
            self.repo.to_string_lossy().into_owned()
        }
    }
}
