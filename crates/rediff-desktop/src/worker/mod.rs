//! The review worker: one dedicated OS thread owning the git +
//! split pipeline, with its own tokio runtime.
//!
//! The [`Splitter`] futures are deliberately `!Send`,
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
//!
//! A finished split stands in the [`crate::cache::splits`] — one file per repo
//! and target — under the hash of its diff: a review of unchanged
//! content is served the stored chunks whole — only the language
//! servers start — while content that moved re-splits and replaces its
//! entry. A regeneration never reads the cache: it asked for a fresh
//! grouping.
//!
//! The worker's own business splits by domain: [`github`] carries every
//! call that is GitHub's own — the reads, the writes, the publish — and
//! the access module they ride; [`peek`] carries the peek family's
//! bodies — the symbol queries, the file read, the hover docs. The
//! loop, the protocol, and the review flow stay here.
//!
//! The GitHub calls run on their own thread beside the worker —
//! [`github_pool`]: they are stateless (the repo path and the stored
//! sign-in carry them), so the open's burst of reads rides beside the
//! split instead of queueing behind it, and a slow read never holds
//! the worker's split hostage. [`WorkerHandle::send`] routes each job
//! to its inbox; the worker keeps the session-bound jobs and the one
//! GitHub job whose guard reads the session — the pull-request list.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};

use futures::channel::mpsc as fmpsc;
use futures::channel::oneshot;
use rediff_core::{
    HoverDocs, SplitChunk, Splitter,
    config::{ContextMode, RediffConfig},
    git,
    github::{
        CheckRun, GithubUser, PendingWorkflowRun, PullRequest, PullRequestDiscussion,
        PullRequestReview, ReviewComment, ReviewEvent, ReviewThread, WorkflowJobLog,
    },
    observer::{SplitEvent, SplitObserver},
};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{autodownload::Notice, cache};

mod github;
mod github_pool;
mod peek;

/// The repo watcher's polling period: how often each visible
/// page re-reads the git state behind it — the branch list on the project
/// page, the reviewed target's fingerprint on the review page. Five
/// seconds is fast enough to feel live, slow enough to stay out of the
/// way of real work: every poll is a handful of git reads on the worker
/// thread.
pub const REPO_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// The pull-request watcher's polling period: how often the watcher
/// re-fetches the open pull-request list to judge what moved — heads,
/// activity, the list itself. Slower than the repo watcher's git reads:
/// every poll is a GitHub API call against the account's rate limit,
/// and the news it carries does not age by the second.
pub const PR_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// The review screen's feedback poll period: how often an open review
/// screen re-reads the pull request's review threads and reviews — new
/// comments and reviews arriving while reviewing surface as toasts on
/// the poll's landings. The pull-request watcher's own cadence: the
/// news ages by the minute, not the second, and every poll is a GitHub
/// API call against the account's rate limit.
pub const FEEDBACK_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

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
    /// The working tree's uncommitted leftovers beyond the index: how
    /// many files `git add -A` would stage — unstaged edits and
    /// deletions of tracked files included, untracked files on top.
    /// `None` when the read failed: the picker hides the stage-all
    /// strip then, the same degrade every other label takes.
    pub unstaged: Option<usize>,
    /// The committer identity the repository's git config carries — the
    /// reviewer behind the comments rediff writes on their behalf.
    /// Best-effort: unset keys stand as `None`.
    pub identity: git::GitIdentity,
}

/// What a review session reviews.
///
/// The serde derives carry the target through the split cache's
/// serialization: the stored entry names what it was split for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewTarget {
    /// The staged changes: the index against `HEAD`, in the main
    /// workspace — no worktree, the tree itself is what gets reviewed.
    WorkingTree,
    /// A branch's committed diff against the default branch,
    /// materialized in a temporary detached worktree.
    Branch { branch: String },
    /// A GitHub pull request: its head commit — fetched from
    /// GitHub's pull ref, the fork's head included — reviewed against
    /// its base branch's branching point, in the same worktree a
    /// branch review uses. `title` names the PR in the header;
    /// `base` is the branch it merges into.
    PullRequest {
        number: u64,
        title: String,
        base: String,
    },
}

impl ReviewTarget {
    /// Whether the review runs in the session's worktree — every
    /// committed-change target does; only the staged review reads the
    /// main checkout itself.
    #[must_use]
    pub const fn uses_worktree(&self) -> bool {
        !matches!(self, Self::WorkingTree)
    }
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
    /// if any, is torn down once the new session stands. `progress`
    /// carries the open's phases out to the UI; it rides out
    /// unbounded, the root drains them onto the status bar.
    OpenProject {
        folder: PathBuf,
        config: RediffConfig,
        reply: oneshot::Sender<Outcome>,
        progress: fmpsc::UnboundedSender<OpenProgress>,
    },
    /// The loaded config changed in Settings: rebuild both splitters
    /// on their existing repos with the new config, and carry the new
    /// config into the session — an auto-install reads it from there.
    /// `reply` lands when the rebuild is done — the status bar's entry
    /// stands while it runs.
    Reconfigure {
        config: RediffConfig,
        reply: oneshot::Sender<()>,
    },
    /// Re-read the branch list and the current marker (the tree may have
    /// moved outside the app since the last read).
    RefreshBranches {
        repo: PathBuf,
        reply: oneshot::Sender<Outcome>,
    },
    /// Fetch the open pull requests of `repo`'s GitHub origin: the
    /// repository from the origin URL, the sign-in from the stored
    /// credential — refreshed ahead of its expiry when it carries the
    /// companion. `Ok(None)` when neither a GitHub origin nor a stored
    /// sign-in is there — the picker hides the section then; `Err`
    /// when the fetch itself failed or the sign-in died and a new one
    /// is owed.
    FetchPullRequests {
        repo: PathBuf,
        reply: oneshot::Sender<Outcome>,
    },
    /// The pull request `number`'s own page: the request's details —
    /// the description, its author, the opening time, the two ends it
    /// stands between — over the conversation comments. The review's
    /// Overview sheet reads it; best-effort like every GitHub read,
    /// the screen toasting the failure and standing with whatever it
    /// held before.
    FetchPullRequestDiscussion {
        repo: PathBuf,
        number: u64,
        reply: oneshot::Sender<Outcome>,
    },
    /// The submitted reviews of `repo`'s pull request `number`: each
    /// review over the verdict it carries and the inline comments it
    /// rides. The review page's sidebar list reads them — and the
    /// header's verdict badge — best-effort like every GitHub read,
    /// the screen toasting the failure and standing with whatever it
    /// held before.
    FetchPullRequestReviews {
        repo: PathBuf,
        number: u64,
        reply: oneshot::Sender<Outcome>,
    },
    /// The review threads of `repo`'s pull request `number`: GitHub's
    /// own grouping of the request's feedback — resolved-able threads
    /// over their comments — the review screen renders them inline and
    /// answers them. The poll rides this job on its cadence;
    /// best-effort like every GitHub read, the screen toasting the
    /// failure and standing with whatever it held before.
    FetchReviewThreads {
        repo: PathBuf,
        number: u64,
        reply: oneshot::Sender<Outcome>,
    },
    /// The Checks section's read of a repository's pull request
    /// `number`: the head's check runs and the workflow runs awaiting
    /// approval on it — the head SHA resolved once for both reads,
    /// each standing or failing on its own. A waiting run is a
    /// workflow run, not a check run: its jobs do not exist until it
    /// is approved, so the Checks API never carries it and the
    /// section stands its rows from this read alone. Best-effort like
    /// every GitHub read — the screen stands each complaint inline
    /// instead of toasting it.
    FetchChecks {
        repo: PathBuf,
        number: u64,
        reply: oneshot::Sender<Outcome>,
    },
    /// The log sheet's fetch: the log text of the job behind the
    /// clicked check — its own GitHub page stands the job's ID whole,
    /// the suite chain reads behind a page that stands none.
    /// Best-effort like every GitHub read — the sheet stands the
    /// complaint in its place.
    FetchCheckLogs {
        repo: PathBuf,
        check: CheckRun,
        reply: oneshot::Sender<Outcome>,
    },
    /// Approve the workflow run `run_id` carries on `repo` — the fork
    /// and first-time-contributor gate GitHub sets before a run from a
    /// public fork starts. GitHub answers `201` when the run is
    /// approved and starts; a run that stands no approval or a
    /// reviewer without the repository's write access refuses as the
    /// outcome's complaint, and the screen toasts the refusal.
    ApproveWorkflowRun {
        repo: PathBuf,
        run_id: u64,
        reply: oneshot::Sender<Outcome>,
    },
    /// Re-run the workflow runs standing behind `check_suite_ids` —
    /// the suites the head's failed or cancelled checks carry — on
    /// `repo`: every job of each run (`failed_only` false) or only the
    /// failed ones (true). The runs resolve through the suite chain at
    /// the job; GitHub answers `201` when a re-run queues and starts,
    /// and a run that will not re-run refuses as the outcome's
    /// complaint — the screen toasts the refusal.
    RerunWorkflowRuns {
        repo: PathBuf,
        check_suite_ids: Vec<u64>,
        failed_only: bool,
        reply: oneshot::Sender<Outcome>,
    },
    /// Set the review thread `thread_id` carries resolved or
    /// unresolved — the whole thread stands or falls together. The
    /// thread's node ID is global: no repository-scoped URL, the client
    /// rides the stored sign-in alone. GitHub may refuse a reviewer
    /// without the repository's write access — the refusal answers as
    /// the outcome's complaint, and the screen reverts its optimistic
    /// stand and toasts it.
    ResolveThread {
        thread_id: String,
        resolved: bool,
        reply: oneshot::Sender<Outcome>,
    },
    /// Post a reply to the review comment `database_id` carries on
    /// `repo`'s pull request `number` — the thread's comment box rides
    /// it, posting immediately. Answers with the new comment's ID —
    /// the key every later operation on it rides — which the screen
    /// stands against its own toasts.
    ReplyReviewComment {
        repo: PathBuf,
        number: u64,
        database_id: u64,
        body: String,
        reply: oneshot::Sender<Outcome>,
    },
    /// Withdraw the review comment `database_id` carries from `repo`'s
    /// pull request — the reviewer's own comment, under their own
    /// sign-in. The screen stands the removal optimistically; GitHub's
    /// refusal answers as the outcome's complaint, and the screen
    /// reverts its stand and toasts it.
    DeleteReviewComment {
        repo: PathBuf,
        database_id: u64,
        reply: oneshot::Sender<Outcome>,
    },
    /// Rewrite the review comment `database_id` carries' body on `repo`'s
    /// pull request — the reviewer's own comment, under their own
    /// sign-in. The screen stands the edit optimistically; GitHub's
    /// refusal answers as the outcome's complaint, and the screen
    /// reverts its stand and toasts it.
    UpdateReviewComment {
        repo: PathBuf,
        database_id: u64,
        body: String,
        reply: oneshot::Sender<Outcome>,
    },
    /// Post one conversation comment on `repo`'s pull request `number`
    /// — the overview sheet's comment box rides it, the comment posted
    /// on the request itself rather than on a line of its diff. The
    /// screen refreshes the discussion once the post lands, the
    /// comment standing in the conversation a moment later.
    PostPullRequestComment {
        repo: PathBuf,
        number: u64,
        body: String,
        reply: oneshot::Sender<Outcome>,
    },
    /// Withdraw the conversation comment `comment_id` carries from
    /// `repo`'s pull request — the overview sheet's row's withdrawal,
    /// the comment posted on the request itself rather than on a line
    /// of its diff. The screen stands the removal optimistically; the
    /// refusal reverts it through the refetch and toasts.
    DeletePullRequestComment {
        repo: PathBuf,
        comment_id: u64,
        reply: oneshot::Sender<Outcome>,
    },
    /// Rewrite the conversation comment `comment_id` carries' body on
    /// `repo`'s pull request — the overview sheet's row's edit, the
    /// reviewer's own comment under their own sign-in. The screen
    /// stands the edit optimistically; the refusal restores the old
    /// body and toasts.
    UpdatePullRequestComment {
        repo: PathBuf,
        comment_id: u64,
        body: String,
        reply: oneshot::Sender<Outcome>,
    },
    /// Stage every uncommitted change of `repo` — `git add -A` from
    /// the app itself: the picker's stage-all strip fires it while
    /// leftovers stand outside the index. Replies with the outcome;
    /// the screen toasts it and refreshes its list.
    StageAll {
        repo: PathBuf,
        reply: oneshot::Sender<Outcome>,
    },
    /// Fetch the pull request's base branch into the checkout —
    /// `git fetch origin <base>` — the remedy the blocked review
    /// offers: the branch's latest commits land, the remote-tracking
    /// ref moves with them, and the review re-runs on the fresh
    /// base. Replies with the outcome; the screen re-reviews on the
    /// success.
    FetchPrBase {
        repo: PathBuf,
        base: String,
        reply: oneshot::Sender<Outcome>,
    },
    /// Submit a review for pull request `number` on GitHub: the review
    /// event, the optional review body, and the inline comments — all
    /// published as one against the pull request's head commit.
    /// Replies with how it landed; the screen removes exactly the
    /// comments it carried from the store.
    SubmitPullRequestReview {
        repo: PathBuf,
        number: u64,
        event: ReviewEvent,
        body: Option<String>,
        comments: Vec<ReviewComment>,
        reply: oneshot::Sender<Outcome>,
    },
    /// Merge pull request `number` on GitHub into the branch it merges
    /// into — the pull-request section's merge button posts it. The
    /// merge method rides GitHub's own pick for the request: its
    /// proposed default among the allowed, else its preference order.
    /// Replies with how it landed; GitHub's refusal (a conflict, a
    /// protection rule, or no write access) travels as the outcome's
    /// complaint.
    MergePullRequest {
        repo: PathBuf,
        number: u64,
        reply: oneshot::Sender<Outcome>,
    },
    /// Close pull request `number` on GitHub without merging it — the
    /// pull-request section's close button posts it. Replies with how it
    /// landed; GitHub's refusal travels as the outcome's complaint.
    ClosePullRequest {
        repo: PathBuf,
        number: u64,
        reply: oneshot::Sender<Outcome>,
    },
    /// The signed-in account's face for the reviewer: the login and the
    /// avatar image the API reports, the store's sign-in asking for
    /// them — and the avatar standing back in the store when the
    /// stored sign-in carried none. The review screen asks when its
    /// reviewer names an account but carries no avatar; best-effort,
    /// the screen stays quiet on the failure.
    FetchUserAvatar { reply: oneshot::Sender<Outcome> },
    /// The repo watcher's state query: the target's current [`RepoState`]
    /// — the branch's tip SHA or the staged state's digest, plus the
    /// staged review's leftover count — which the review page compares
    /// against the baselines its split ran on. An `Err` means git itself
    /// failed and the watcher stays quiet this tick rather than cry
    /// wolf.
    RepoFingerprint {
        repo: PathBuf,
        target: ReviewTarget,
        reply: oneshot::Sender<Outcome>,
    },
    /// The full review flow for a target: resolve its refs, ensure
    /// the language servers it needs, shut down the other splitter's
    /// servers, and split — unless the split cache already holds this
    /// exact diff, in which case the stored chunks stand and only the
    /// servers start. `progress` carries the review's progress out to
    /// the UI — the worker's phases and the split's events alike;
    /// `notices` carries the auto-download's install notices — both
    /// ride out unbounded, the review screen drains them. `cancel`
    /// aborts the flow when the reviewer cancels it.
    Review {
        target: ReviewTarget,
        reply: oneshot::Sender<Outcome>,
        progress: fmpsc::UnboundedSender<ReviewProgress>,
        notices: fmpsc::UnboundedSender<Notice>,
        cancel: CancelToken,
    },
    /// Re-run the review flow for `target`, steered by an optional
    /// reviewer comment: the comment rides with a fresh split of the
    /// target's diff (no history carries over between splits).
    /// `context_mode` is the dialog's one-time switch — it overrides
    /// the configured mode for this split alone; the config file is
    /// never touched. Replies exactly like a Review.
    Regenerate {
        target: ReviewTarget,
        comment: Option<String>,
        context_mode: ContextMode,
        reply: oneshot::Sender<Outcome>,
        progress: fmpsc::UnboundedSender<ReviewProgress>,
        notices: fmpsc::UnboundedSender<Notice>,
        cancel: CancelToken,
    },
    /// Resolve the symbol at `file`:`line`:`character` (zero-based,
    /// the LSP unit) through the target's language servers:
    /// definitions first, references when none answer. The review
    /// page's peek sheets ask for one per Ctrl/Cmd+click.
    Peek {
        target: ReviewTarget,
        file: PathBuf,
        line: u32,
        character: u32,
        reply: oneshot::Sender<Outcome>,
    },
    /// Read `path`'s whole content for a peek sheet — from the
    /// checkout the target's splitter is rooted at.
    PeekFile {
        target: ReviewTarget,
        path: PathBuf,
        reply: oneshot::Sender<Outcome>,
    },
    /// The hover answer for the symbol at `file`:`line`:`character`
    /// (zero-based, the LSP unit) through the target's language
    /// servers: its docs, and whether it has a definition. The review
    /// page's hover card and underline ask for one per
    /// Ctrl/Cmd+hover over a symbol.
    Hover {
        target: ReviewTarget,
        file: PathBuf,
        line: u32,
        character: u32,
        reply: oneshot::Sender<Outcome>,
    },
}

impl Job {
    /// Whether the job rides the GitHub pool's inbox rather than the
    /// worker's: every GitHub job but the pull-request list — the one
    /// whose "no project is open" guard reads the session, which lives
    /// on the worker. The pool's jobs are stateless: the repo path and
    /// the stored sign-in carry them all, so they run beside the split
    /// instead of queueing behind it.
    const fn is_github_pool(&self) -> bool {
        matches!(
            self,
            Self::FetchPullRequestDiscussion { .. }
                | Self::FetchPullRequestReviews { .. }
                | Self::FetchReviewThreads { .. }
                | Self::ResolveThread { .. }
                | Self::ReplyReviewComment { .. }
                | Self::DeleteReviewComment { .. }
                | Self::UpdateReviewComment { .. }
                | Self::PostPullRequestComment { .. }
                | Self::DeletePullRequestComment { .. }
                | Self::UpdatePullRequestComment { .. }
                | Self::FetchUserAvatar { .. }
                | Self::SubmitPullRequestReview { .. }
                | Self::MergePullRequest { .. }
                | Self::ClosePullRequest { .. }
                | Self::FetchChecks { .. }
                | Self::FetchCheckLogs { .. }
                | Self::ApproveWorkflowRun { .. }
                | Self::RerunWorkflowRuns { .. }
        )
    }

    /// What the drain weighs: a user-initiated job — the kind a waiting
    /// screen blocks on — never drops behind a watcher's poll, and a
    /// watcher's poll never drops one. Within one class the latest job
    /// wins, as before. The pool's jobs never ride the drain — their
    /// classes stand only for the record, the pull-request list's the
    /// one that still weighs.
    const fn priority(&self) -> u8 {
        match self {
            // Stage-all and the base-branch fetch are waiting screens'
            // jobs like the others — the screen blocks on their answer
            // to act on it.
            Self::OpenProject { .. }
            | Self::Review { .. }
            | Self::Regenerate { .. }
            | Self::StageAll { .. }
            | Self::FetchPrBase { .. } => 2,
            // A peek is user-initiated but cheap: it queues with the
            // watchers rather than jumping a split — the language
            // servers it queries are the split's, and asking mid-split
            // would only queue behind it anyway. The pull-request list
            // rides here too: user-facing but not urgent — a watcher
            // poll never drops it, and it never jumps a review the
            // reviewer is waiting on. The pool's jobs stand at the same
            // class for the record — the drain never weighs them; the
            // pool's inbox runs them first in, first run.
            Self::Reconfigure { .. }
            | Self::Peek { .. }
            | Self::PeekFile { .. }
            | Self::FetchPullRequests { .. }
            | Self::FetchPullRequestDiscussion { .. }
            | Self::FetchPullRequestReviews { .. }
            | Self::FetchReviewThreads { .. }
            | Self::ResolveThread { .. }
            | Self::ReplyReviewComment { .. }
            | Self::DeleteReviewComment { .. }
            | Self::UpdateReviewComment { .. }
            | Self::PostPullRequestComment { .. }
            | Self::DeletePullRequestComment { .. }
            | Self::UpdatePullRequestComment { .. }
            | Self::FetchUserAvatar { .. }
            | Self::SubmitPullRequestReview { .. }
            | Self::MergePullRequest { .. }
            | Self::ClosePullRequest { .. }
            | Self::FetchChecks { .. }
            | Self::FetchCheckLogs { .. }
            | Self::ApproveWorkflowRun { .. }
            | Self::RerunWorkflowRuns { .. } => 1,
            // Hover rides with the watchers: the docs under the pointer
            // are the most transient job there is — the next hover event
            // supersedes it within milliseconds — and a drain must never
            // drop the peek a waiting sheet blocks on.
            Self::RefreshBranches { .. } | Self::RepoFingerprint { .. } | Self::Hover { .. } => 0,
        }
    }

    /// The job's class, for the log line — what ran, nothing more.
    const fn label(&self) -> &'static str {
        match self {
            Self::OpenProject { .. } => "open-project",
            Self::Reconfigure { .. } => "reconfigure",
            Self::RefreshBranches { .. } => "refresh-branches",
            Self::FetchPullRequests { .. } => "fetch-pull-requests",
            Self::FetchPullRequestDiscussion { .. } => "fetch-pr-discussion",
            Self::FetchPullRequestReviews { .. } => "fetch-pr-reviews",
            Self::FetchReviewThreads { .. } => "fetch-review-threads",
            Self::FetchChecks { .. } => "fetch-checks",
            Self::FetchCheckLogs { .. } => "fetch-check-logs",
            Self::ApproveWorkflowRun { .. } => "approve-workflow-run",
            Self::RerunWorkflowRuns { .. } => "rerun-workflow-runs",
            Self::ResolveThread { .. } => "resolve-thread",
            Self::ReplyReviewComment { .. } => "reply-review-comment",
            Self::DeleteReviewComment { .. } => "delete-review-comment",
            Self::UpdateReviewComment { .. } => "update-review-comment",
            Self::PostPullRequestComment { .. } => "post-pull-request-comment",
            Self::DeletePullRequestComment { .. } => "delete-pull-request-comment",
            Self::UpdatePullRequestComment { .. } => "update-pull-request-comment",
            Self::StageAll { .. } => "stage-all",
            Self::FetchPrBase { .. } => "fetch-pr-base",
            Self::SubmitPullRequestReview { .. } => "submit-pr-review",
            Self::MergePullRequest { .. } => "merge-pr",
            Self::ClosePullRequest { .. } => "close-pr",
            Self::FetchUserAvatar { .. } => "fetch-user-avatar",
            Self::RepoFingerprint { .. } => "repo-fingerprint",
            Self::Review { .. } => "review",
            Self::Regenerate { .. } => "regenerate",
            Self::Peek { .. } => "peek",
            Self::PeekFile { .. } => "peek-file",
            Self::Hover { .. } => "hover",
        }
    }
}

/// One project's splitting session: the main repo and its detached
/// `/tmp` worktree, with one splitter rooted at each. The splitters
/// are built at project open; their language servers start on the
/// first split that needs them and stand while the session lives —
/// leaving a diff or browsing the projects list keeps them warm, and
/// only a teardown (opening a different project, or the app's exit),
/// or a reconfigure, stops them.
struct ProjectSession {
    repo: PathBuf,
    worktree: PathBuf,
    config: RediffConfig,
    main: Splitter,
    branch: Splitter,
    /// Where the split cache stands: a directory under the store, one
    /// file per repo and target within. `None` where the platform has
    /// no cache directory — caching off, every review splits.
    cache_dir: Option<PathBuf>,
}

/// Why a review dispatch failed, sorted into what the screen does
/// with it: the message every failure carries, and — when the app
/// can fix the failure itself — the remedy the screen offers as a
/// button, instead of leaving the reviewer at a terminal.
#[derive(Debug)]
pub enum ReviewFailure {
    /// The pull request's base branch has commits the checkout has
    /// not fetched: `git fetch origin <base>` lands them and the
    /// review re-runs on the fresh base. The blocked pane's button.
    BaseNotFetched { base: String, message: String },
    /// Any other failure — a git error, a dead sign-in, a split
    /// that gave up. The message is all there is; the pane offers
    /// its retry.
    Other(String),
}

impl From<String> for ReviewFailure {
    /// The plain-string failures ride in unchanged: every error site
    /// that is not the base block becomes [`ReviewFailure::Other`].
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// The watcher's read of a review target's repo state: the fingerprint
/// the split baselined on, plus — for the staged review — the working
/// tree's leftovers outside the index.
#[derive(Debug)]
pub struct RepoState {
    /// The fingerprint the split baselined on: the branch's tip SHA,
    /// the pull request's head commit, or the staged state's digest.
    /// `None` when the target has nothing to compare yet — a pull
    /// request before its first fetch — or the read failed.
    pub fingerprint: Option<String>,
    /// The staged review's leftovers: how many files `git add -A` would
    /// stage. `None` for every other target — a branch or pull-request
    /// review reads committed changes the checkout's working tree never
    /// touches — and for the staged target when the read failed.
    pub leftovers: Option<usize>,
}

/// A finished review: the split chunks and the fingerprint of the
/// repo state the diff was fetched from.
#[derive(Debug)]
pub struct ReviewResult {
    pub chunks: Vec<SplitChunk>,
    /// The branch's tip SHA or the staged state's digest. `None` when
    /// the fingerprint could not be determined — the watcher stays
    /// quiet for such reviews.
    pub fingerprint: Option<String>,
    /// The working tree's leftover count the staged review baselined
    /// on — the watcher fires the leftovers' banner on the count moving
    /// away from it, while leftovers still stand. `None` for the other
    /// targets and when the read failed at split time.
    pub leftovers: Option<usize>,
}

/// What a peek query answered: definitions, or references when the
/// servers found no definition. The review page's Ctrl/Cmd+click asks
/// for one and labels the sheet with the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeekKind {
    Definition,
    References,
}

/// One location a peek query resolved: a definition or a reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeekLocation {
    /// Repo-relative path of the file the location lives in — the same
    /// shape the diff headers name files by.
    pub path: PathBuf,
    /// The one-based line in that file, for the picker's `path:line`
    /// row and the sheet's jump target.
    pub line: usize,
    /// The symbol's name, when the server reported one — plain
    /// definition/reference locations carry none.
    pub name: Option<String>,
    /// The location's range in LSP units — zero-based lines, zero-based
    /// UTF-16 characters: `(start_line, start_char, end_line, end_char)`.
    /// The sheet highlights where the query landed; `None` when the
    /// server reported no range.
    pub range: Option<(usize, usize, usize, usize)>,
    /// The location's own line plus the lines around it — the picker's
    /// preview. Read from the checkout the sheet opens the file at: a
    /// hit lands where the checkout holds it now.
    pub context: Option<PeekContext>,
}

/// The lines around a peek location, with the location's own line
/// marked — the picker's preview of what a hit holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeekContext {
    /// Up to five lines of code, the location's own included.
    pub lines: Vec<String>,
    /// Where in [`PeekContext::lines`] the location's own line sits.
    pub index: usize,
}

/// A peek query's answer: what kind it was, every location it found —
/// empty when nothing answers — and whether a definition lay outside
/// the project. An empty answer carrying the flag is the standard-library
/// case: the symbol is defined somewhere the checkout does not hold, and
/// the sheet says so rather than searching the project's references.
#[derive(Debug, Clone)]
pub struct PeekOutcome {
    pub kind: PeekKind,
    pub locations: Vec<PeekLocation>,
    /// Whether the servers answered with a definition the checkout does
    /// not hold — read when [`PeekOutcome::locations`] stands empty.
    pub outside_project: bool,
}

/// A peek sheet's file content: the whole file, as the checkout the
/// target's splitter is rooted at holds it.
#[derive(Debug, Clone)]
pub struct PeekFileOutcome {
    pub path: PathBuf,
    pub content: String,
}

/// A hover query's answer: the symbol's docs — `None` when no server
/// says anything about the spot — and whether the servers know a
/// definition for it. The flag drives the review's underline: a
/// Ctrl/Cmd-hovered symbol the servers hold a definition for draws as
/// a link, the way a clickable one reads.
#[derive(Debug, Clone)]
pub struct HoverOutcome {
    pub docs: Option<HoverDocs>,
    pub defined: bool,
}

/// The Checks section's fetch's answer: the head's check runs and the
/// workflow runs awaiting approval on it. The head SHA stands resolved
/// once for both reads — and each read stands or fails on its own, the
/// screen standing each complaint in its section's place. A fetch that
/// fell before the reads began (no context, no head) stands the same
/// complaint in both.
#[derive(Debug)]
pub struct ChecksAnswer {
    /// The head's check runs: `Ok` with every check GitHub carries —
    /// an empty list when the head carries none — `Err` when the read
    /// itself failed.
    pub checks: Result<Vec<CheckRun>, String>,
    /// The head's workflow runs awaiting approval: `Ok` with every
    /// waiting run GitHub carries — an empty list when the head's runs
    /// all stand past the gate — `Err` when the read itself failed.
    pub pending: Result<Vec<PendingWorkflowRun>, String>,
}

/// What comes back. Every failure path is a string — the UI surfaces it
/// verbatim as a copyable notification.
pub enum Outcome {
    Project(Result<ProjectInfo, String>),
    Review(Result<ReviewResult, String>),
    /// A review dispatch blocked on a base branch the checkout has
    /// not fully fetched: the message, and the branch — the screen
    /// offers the fetch as a button and re-reviews on what it lands,
    /// instead of leaving the reviewer at a terminal.
    ReviewBlocked {
        message: String,
        base: String,
    },
    /// The base-branch fetch's answer: `Ok` when the fetch landed,
    /// `Err` with git's complaint — the screen re-reviews on the
    /// success and toasts the failure.
    Fetched(Result<(), String>),
    /// The watcher's state answer: the target's current [`RepoState`].
    /// `Err` a git failure the watcher ignores rather than surfaces.
    Fingerprint(Result<RepoState, String>),
    /// The open pull requests of a GitHub origin: `Ok(None)` when the
    /// repository is no GitHub one or no sign-in is stored — the
    /// picker hides the section then; `Err` when the fetch itself
    /// failed or the sign-in died.
    PullRequests(Result<Option<Vec<PullRequest>>, String>),
    /// The pull request's own page: `Ok` with the request's details —
    /// its description, author, opening time, two ends, and the
    /// conversation comments — `Err` when the fetch itself failed.
    /// The review's Overview sheet reads it.
    PullRequestDiscussion(Result<PullRequestDiscussion, String>),
    /// The pull request's submitted reviews: `Ok` with each review
    /// over the verdict it carries and its inline comments — an empty
    /// list when the request carries no review — `Err` when the fetch
    /// itself failed. The review screen's sidebar list and its header's
    /// verdict badge read them.
    PullRequestReviews(Result<Vec<PullRequestReview>, String>),
    /// The pull request's review threads: `Ok` with every thread GitHub
    /// carries — resolved-able threads over their comments — an empty
    /// list when the request carries none — `Err` when the fetch itself
    /// failed. The review screen renders them inline and answers them.
    ReviewThreads(Result<Vec<ReviewThread>, String>),
    /// The Checks section's fetch's answer: the head's check runs and
    /// the workflow runs awaiting approval on it — each read standing
    /// or failing on its own ([`ChecksAnswer`]). The review sidebar's
    /// Checks section reads them; the screen stands each complaint
    /// inline.
    Checks(ChecksAnswer),
    /// One check's job logs: `Ok` with the job behind the clicked check
    /// run over its log text — a log failure stands in the job's place —
    /// `Err` when the chain itself failed. The log sheet reads them.
    CheckLogs(Result<WorkflowJobLog, String>),
    /// The run's approval: `Ok` with the approved run's ID — the key
    /// the row was stood under — `Err` with the API's refusal when it
    /// will not (a run that stands no approval, or a reviewer without
    /// the repository's write access). The screen re-reads the section
    /// and toasts the refusal.
    WorkflowRunApproved(Result<u64, String>),
    /// The re-run's answer: `Ok` when every workflow run behind the
    /// failed or cancelled checks started again — every job or only
    /// the failed ones, as asked — `Err` with the API's refusal when
    /// it will not (a run still in progress, or a reviewer without the
    /// repository's write access). The screen re-reads the section and
    /// toasts either.
    WorkflowRerun(Result<(), String>),
    /// The thread's resolved stand: `Ok` when GitHub stands the thread
    /// resolved or unresolved as asked — `Err` with the API's refusal
    /// when it will not (a reviewer without the repository's write
    /// access, most often). The screen reverts its optimistic stand on
    /// the refusal and toasts it.
    ThreadResolved(Result<(), String>),
    /// The reply's post: `Ok` with the new comment's ID — the key every
    /// later operation on it rides — `Err` with the API's complaint. The
    /// screen reverts its optimistic card and toasts the failure.
    CommentReplied(Result<u64, String>),
    /// The comment's withdrawal: `Ok` when GitHub carries the comment
    /// no more — `Err` with the API's refusal when it will not. The
    /// screen reverts its optimistic removal and toasts the refusal.
    CommentDeleted(Result<(), String>),
    /// The comment's edit: `Ok` when GitHub carries the new body — `Err`
    /// with the API's refusal when it will not. The screen restores the
    /// old body and toasts the refusal.
    CommentUpdated(Result<(), String>),
    /// The conversation comment's post: `Ok` when GitHub carries the
    /// comment, `Err` with the API's refusal when it will not. The
    /// screen empties its box on the success and refreshes the
    /// discussion; the refusal toasts and leaves the text standing.
    CommentPosted(Result<(), String>),
    /// The stage-all job's answer: `Ok` when `git add -A` landed,
    /// `Err` with git's complaint — the screen toasts either.
    Staged(Result<(), String>),
    /// The GitHub publish's answer: `Ok` when the review landed, `Err`
    /// with the API's complaint. The screen removes the published
    /// comments from the store and toasts either way.
    Published(Result<(), String>),
    /// The merge's answer: `Ok` when the pull request merged into the
    /// branch it merges into, `Err` with the API's refusal when it will
    /// not (a conflict, a protection rule, or no write access). The
    /// screen toasts either.
    PullRequestMerged(Result<(), String>),
    /// The close's answer: `Ok` when the pull request closed without
    /// merging, `Err` with the API's refusal when it will not. The
    /// screen toasts either.
    PullRequestClosed(Result<(), String>),
    /// The signed-in account's face, via the API: `Ok` with the login
    /// and the avatar image — the review screen stamps the avatar onto
    /// its reviewer — `Err` when no sign-in stands or the API refused.
    /// Best-effort: the screen stays quiet on the failure.
    UserAvatar(Result<GithubUser, String>),
    /// A peek query's locations — `Ok` with empty locations when no
    /// server answers the spot, `Err` when the query itself failed.
    Peek(Result<PeekOutcome, String>),
    /// A peek sheet's file content.
    PeekFile(Result<PeekFileOutcome, String>),
    /// A hover query's docs and definition flag — the payload carries
    /// both even when neither answers, `Err` when the query itself
    /// failed.
    Hover(Result<HoverOutcome, String>),
}

/// The UI-side handle: clone-free sends into the worker's inbox and
/// the GitHub pool's. Every screen that dispatches jobs holds a clone —
/// one inbox each, one thread each. [`Job::is_github_pool`] decides
/// the inbox at the send, so no caller weighs the split.
#[derive(Clone)]
pub struct WorkerHandle {
    tx: Sender<Job>,
    github_tx: Sender<Job>,
}

impl WorkerHandle {
    /// Queue `job` on the inbox it rides — the pool's for the GitHub
    /// jobs, the worker's for the rest. Returns false when that inbox
    /// is gone — the app should treat that as fatal-ish and notify,
    /// though in practice it never is.
    pub fn send(&self, job: Job) -> bool {
        if job.is_github_pool() {
            self.github_tx.send(job).is_ok()
        } else {
            self.tx.send(job).is_ok()
        }
    }
}

/// Start the worker thread and the GitHub pool beside it. Both outlive
/// every view: they exit when their inbox senders are dropped (app
/// shutdown).
pub fn spawn() -> WorkerHandle {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("rediff-review".to_owned())
        .spawn(move || run(&rx))
        .expect("the review worker thread spawns");
    let github_tx = github_pool::spawn();
    WorkerHandle { tx, github_tx }
}

/// A worker handle that accepts jobs but never answers them: both
/// inboxes — the worker's and the pool's — are kept open and unread, so
/// every job stays queued with its reply sender intact.
///
/// Tests that read the state an action stands up — the optimistic reply,
/// the withdrawn comment, the rewritten body — ride this handle. The real
/// pool's GitHub reads fail fast without a sign-in (as on CI, where no
/// token stands), and that fast answer would revert the stand before the
/// test reads it. An unanswered inbox holds the stand: the awaiting task
/// is resolved neither with an answer nor with a "lost job" (the sender
/// is never dropped), so it stands pending and the read sees the stand.
///
/// The receivers are leaked on purpose — dropping them, or any job they
/// would hold, closes the channels and drops the reply senders,
/// resolving the awaiting tasks and reverting the stands. The leaks die
/// with the process.
#[cfg(test)]
pub fn spawn_silent() -> WorkerHandle {
    let (tx, rx) = mpsc::channel();
    std::mem::forget(rx);
    let (github_tx, github_rx) = mpsc::channel();
    std::mem::forget(github_rx);
    WorkerHandle { tx, github_tx }
}

/// A worker already gone at the door: the inbox's receiver is dropped,
/// and every send fails at once. The optimistic stands have no answer
/// to wait for — the dispatch's door business unwinds them right away,
/// and the test reads the unwinding. The sibling of [`spawn_silent`]:
/// that one holds the stand pending, this one takes it back down.
#[cfg(test)]
pub fn spawn_dead() -> WorkerHandle {
    let (tx, rx) = mpsc::channel();
    drop(rx);
    let (github_tx, github_rx) = mpsc::channel();
    drop(github_rx);
    WorkerHandle { tx, github_tx }
}

/// Drain the inbox down to one job — but not simply the latest: the
/// highest-priority queued job runs, the latest of its class (see
/// [`Job::priority`]). Their oneshot replies drop with the jobs: a
/// watcher's dropped reply costs one skipped tick, a dropped user job
/// surfaces as the screen's retry pane.
fn next_job(rx: &Receiver<Job>, first: Job) -> Job {
    let mut job = first;
    while let Ok(next) = rx.try_recv() {
        if next.priority() >= job.priority() {
            job = next;
        }
    }
    job
}

/// A current-thread runtime with every driver: the core's pipeline uses
/// `tokio::process` and tasks, all of which run fine on one thread — and
/// the `!Send` split futures never leave it. The GitHub pool rides the
/// same builder on its own thread: its jobs are network-bound awaits,
/// and one thread drives them all in arrival order.
pub fn worker_runtime() -> Option<tokio::runtime::Runtime> {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => Some(runtime),
        Err(err) => {
            tracing::error!("the review worker cannot start its runtime: {err}");
            None
        }
    }
}

/// The review dispatch's body — what the Review and Regenerate jobs
/// share: the session's review flow, steered by an optional comment and
/// a one-time context-mode override, allowed (or not) to stand on the
/// split cache, run on the worker's runtime and raced against the
/// dispatch's cancel, answered as the outcome. No session standing: the
/// "no project is open" error.
// Nine positional handles is the shape the worker's dispatches grow
// to; a params struct would only rename them.
#[allow(clippy::too_many_arguments)]
fn review_job(
    runtime: &tokio::runtime::Runtime,
    session: &mut Option<ProjectSession>,
    target: &ReviewTarget,
    comment: Option<&str>,
    context_mode: Option<ContextMode>,
    from_cache: bool,
    progress: fmpsc::UnboundedSender<ReviewProgress>,
    notices: &fmpsc::UnboundedSender<Notice>,
    cancel: &CancelToken,
) -> Outcome {
    session.as_mut().map_or_else(
        || Outcome::Review(Err("no project is open".to_owned())),
        |session| {
            review_outcome(runtime.block_on(review_cancellable(
                cancel,
                review(
                    session,
                    target,
                    comment,
                    context_mode,
                    from_cache,
                    progress,
                    notices,
                ),
            )))
        },
    )
}

/// The worker loop: receive a job, drain the inbox down to one job
/// (latest wins within a priority class), run it, reply. A single
/// sequential thread means two rapid branch clicks can never interleave
/// their review flows — and the LSP shutdowns ride the same
/// serialization.
fn run(rx: &Receiver<Job>) {
    let Some(runtime) = worker_runtime() else {
        return;
    };

    let mut session: Option<ProjectSession> = None;

    while let Ok(job) = rx.recv() {
        let job = next_job(rx, job);
        tracing::debug!("running {}", job.label());
        // The app does not die on a job: a panicked job drops its reply
        // sender with the panicked arm — the UI side resolves the drop
        // to "no outcome", which the generation guard ignores — and the
        // loop stands for the next. A thread that died with its job
        // would leave every later dispatch waiting on a worker that
        // never answers again.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_job(&runtime, &mut session, job);
        }))
        .is_err()
        {
            tracing::error!("a worker job panicked — the worker stands");
        }
    }
    // Shutdown: the channel closed — stop the servers and drop the
    // worktree. Best-effort like all cleanup.
    if let Some(session) = session.take() {
        teardown_session(&runtime, session);
    }
}

/// One job's dispatch. The job is consumed: every branch takes its
/// reply sender out and answers it. A dropped sender resolves the UI
/// side to "no outcome", which the generation guard ignores.
fn run_job(runtime: &tokio::runtime::Runtime, session: &mut Option<ProjectSession>, job: Job) {
    match job {
        Job::OpenProject {
            folder,
            config,
            reply,
            progress,
        } => {
            let _ = reply.send(open_project(runtime, session, &folder, config, &progress));
        }
        Job::Reconfigure { config, reply } => {
            reconfigure(runtime, session, config);
            let _ = reply.send(());
        }
        Job::RefreshBranches { repo, reply } => {
            let _ = reply.send(Outcome::Project(project_info(&repo)));
        }
        Job::FetchPullRequests { repo, reply } => {
            // The pull-request list: the one GitHub job that rides the
            // worker — its "no project is open" guard reads the
            // session, which lives here.
            github::dispatch_pull_list_job(runtime, session.is_some(), &repo, reply);
        }
        Job::FetchPullRequestDiscussion { .. }
        | Job::FetchPullRequestReviews { .. }
        | Job::FetchReviewThreads { .. }
        | Job::ResolveThread { .. }
        | Job::ReplyReviewComment { .. }
        | Job::DeleteReviewComment { .. }
        | Job::UpdateReviewComment { .. }
        | Job::PostPullRequestComment { .. }
        | Job::DeletePullRequestComment { .. }
        | Job::UpdatePullRequestComment { .. }
        | Job::FetchUserAvatar { .. }
        | Job::SubmitPullRequestReview { .. }
        | Job::MergePullRequest { .. }
        | Job::ClosePullRequest { .. }
        | Job::FetchChecks { .. }
        | Job::FetchCheckLogs { .. }
        | Job::ApproveWorkflowRun { .. }
        | Job::RerunWorkflowRuns { .. } => {
            // The GitHub jobs' business rides the pool's inbox —
            // [`WorkerHandle::send`] routes them there, so none of them
            // arrives here.
            unreachable!("the GitHub jobs ride the pool's inbox");
        }
        Job::StageAll { .. } | Job::RepoFingerprint { .. } | Job::FetchPrBase { .. } => {
            // The repository's own business — no session needed.
            dispatch_repo_job(job);
        }
        Job::Review {
            target,
            reply,
            progress,
            notices,
            cancel,
        } => {
            let _ = reply.send(review_job(
                runtime, session, &target, None, None, true, progress, &notices, &cancel,
            ));
        }
        Job::Regenerate {
            target,
            comment,
            context_mode,
            reply,
            progress,
            notices,
            cancel,
        } => {
            // A regeneration never reads the cache: it asked for a
            // fresh grouping.
            let _ = reply.send(review_job(
                runtime,
                session,
                &target,
                comment.as_deref(),
                Some(context_mode),
                false,
                progress,
                &notices,
                &cancel,
            ));
        }
        Job::Peek { .. } | Job::PeekFile { .. } | Job::Hover { .. } => {
            peek::run_peek_job(runtime, session, job);
        }
    }
}

/// The session-free jobs: the repository's own business, live or not —
/// the git runs on the repo path alone. Each answers its reply; the
/// loop routes them here so the session-bound arms stay the loop's
/// whole business. The GitHub publish is no longer one of them: it
/// rides the pool's inbox.
fn dispatch_repo_job(job: Job) {
    match job {
        Job::StageAll { repo, reply } => {
            // Staging is the repository's own business: `git add -A`
            // runs on the repo path alone.
            let _ = reply.send(Outcome::Staged(
                git::stage_all(&repo).map_err(|err| err.to_string()),
            ));
        }
        Job::RepoFingerprint {
            repo,
            target,
            reply,
        } => {
            let _ = reply.send(Outcome::Fingerprint(repo_state(&repo, &target)));
        }
        Job::FetchPrBase { repo, base, reply } => {
            // The fetch is the repository's own business: `git fetch
            // origin <base>` runs on the repo path alone.
            let _ = reply.send(Outcome::Fetched(
                git::fetch_branch(&repo, git::GITHUB_REMOTE, &base).map_err(|err| err.to_string()),
            ));
        }
        _ => unreachable!("only the session-free jobs arrive"),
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
    progress: &fmpsc::UnboundedSender<OpenProgress>,
) -> Outcome {
    let report = |phase: OpenProgress| {
        let _ = progress.unbounded_send(phase);
    };
    // repo_root doubles as the "is this a git repository?" check: its
    // failure is exactly the not-a-repo notification.
    report(OpenProgress::ReadingProject);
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
    report(OpenProgress::MaterializingWorktree);
    let worktree = match git::worktree_add_detached(&repo, "HEAD") {
        Ok(worktree) => worktree,
        Err(err) => return Outcome::Project(Err(err.to_string())),
    };
    let built = ProjectSession {
        main: Splitter::new(&repo, config.clone()).with_checkout(repo.clone()),
        branch: Splitter::new(&worktree, config.clone()).with_checkout(repo.clone()),
        repo,
        worktree,
        config,
        cache_dir: cache::splits::default_dir(),
    };
    if let Some(old) = session.take() {
        report(OpenProgress::CleaningUpPreviousSession);
        teardown_session(runtime, old);
    }
    *session = Some(built);
    Outcome::Project(Ok(info))
}

/// The loaded config changed: rebuild both splitters on their
/// existing repos with it. The servers restart lazily on the next
/// split. The session's own config goes with them — an auto-install
/// reads it from there, and the old config must not stand under it.
/// Fire-and-forget: the Settings save already reported its own
/// outcome.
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
    session.config = config;
    session.main =
        Splitter::new(&session.repo, session.config.clone()).with_checkout(session.repo.clone());
    session.branch = Splitter::new(&session.worktree, session.config.clone())
        .with_checkout(session.repo.clone());
    // The cached splits were computed under the old config — the model
    // may group differently now. Drop them: the next review splits
    // fresh and the cache stands again.
    cache::splits::drop_for(session.cache_dir.as_deref(), &session.repo);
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
    // The uncommitted leftovers ride the same degrade: a failed read
    // hides the stage-all strip rather than blocking the open.
    let unstaged = match git::unstaged_file_count(repo) {
        Ok(count) => Some(count),
        Err(err) => {
            tracing::warn!(
                "cannot read the uncommitted state of `{}`: {err}",
                repo.display()
            );
            None
        }
    };
    Ok(ProjectInfo {
        repo_root: repo.to_path_buf(),
        branches,
        remote_branches,
        current: git::current_branch(repo),
        default_branch,
        working_tree,
        unstaged,
        identity: git::user_identity(repo),
    })
}

/// The current [`RepoState`] of a review target: the fingerprint the
/// split baselined on — the branch's tip SHA — `None` when the branch
/// does not exist — or the staged state's digest, plus, for the staged
/// review, the leftovers outside the index. The same reads the review
/// flow baselines on, so the comparison is apples to apples. The
/// leftover count degrades quietly: a failed read answers `None`, the
/// same stance the picker's stage-all strip takes.
fn repo_state(repo: &std::path::Path, target: &ReviewTarget) -> Result<RepoState, String> {
    match target {
        ReviewTarget::Branch { branch } => {
            let fingerprint = git::rev_parse_commit(repo, branch).map_err(|err| err.to_string())?;
            Ok(RepoState {
                fingerprint,
                leftovers: None,
            })
        }
        ReviewTarget::WorkingTree => {
            let fingerprint = git::working_tree_fingerprint(repo).map_err(|err| err.to_string())?;
            let leftovers = git::unstaged_file_count(repo).ok();
            Ok(RepoState {
                fingerprint: Some(fingerprint),
                leftovers,
            })
        }
        ReviewTarget::PullRequest { number, .. } => {
            // The fetched head ref: stable once the review fetched
            // it — the watcher sees movement only when a re-fetch
            // moves it. `None` before the first fetch: there is
            // nothing to compare against yet.
            let fingerprint = git::rev_parse_commit(repo, &git::pull_ref(*number))
                .map_err(|err| err.to_string())?;
            Ok(RepoState {
                fingerprint,
                leftovers: None,
            })
        }
    }
}

/// The review dispatch's progress as the UI reads it: the worker's own
/// phases — the git and network work that stands ahead of (and around)
/// the split — plus the splitter's events as they ride through. The
/// status bar's split entry reads the enum — the bar is the source of
/// truth of what runs, so no phase goes unreported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewProgress {
    /// Resolving what the review stands on: the target's refs. Branch
    /// and staged targets resolve locally; a pull request's two network
    /// trips report their own detail below.
    ResolvingRefs,
    /// Weighing a pull request's base branch against the remote — the
    /// `ls-remote` that tells whether the checkout's base has caught
    /// up with it.
    CheckingBase {
        /// The PR's base branch name.
        branch: String,
    },
    /// Fetching a pull request's head commit from GitHub — the ref the
    /// diff stands on, fetched whole whether the PR moved or not.
    FetchingPullHead {
        /// The pull request's number.
        number: u64,
    },
    /// Scanning the diff's changed files and ensuring the language
    /// servers they need — installs toast and stand on the bar as they
    /// ride.
    EnsuringLanguageServers,
    /// Computing the raw diff — the text the split cache hashes.
    ComputingDiff,
    /// The split cache stands this exact diff's chunks: no split runs,
    /// the worktree moves to the reviewed tip and the servers start.
    CacheHit,
    /// No stored split for this diff: the full review runs.
    CacheMiss,
    /// Moving the worktree to the reviewed tip — the servers and the
    /// peek sheets read files from it.
    UpdatingWorktree,
    /// The splitter's own events, verbatim.
    Split(SplitEvent),
}

/// The project open's progress as the UI reads it: the phases the open
/// walks through — reading the repo, materializing the review
/// worktree, cleaning up the previous session. The status bar carries
/// them; the opening pane stands on its own mood.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenProgress {
    /// Reading the repository: its root, the branch list, the current
    /// marker, and the committer identity.
    ReadingProject,
    /// Materializing the review worktree — a detached checkout of
    /// HEAD into the temp directory the branch reviews run in.
    MaterializingWorktree,
    /// Stopping the previous session's servers and removing its
    /// worktree — the cleanup behind the new session.
    CleaningUpPreviousSession,
}

/// The observer backed by the UI's progress channel: events ride out
/// unbounded — the review screen drains them — and a gone receiver means
/// the UI moved on. Progress is best-effort: a failed send never fails
/// the review.
struct MpscObserver(fmpsc::UnboundedSender<ReviewProgress>);

impl MpscObserver {
    /// Report a review phase the worker itself owns — the git and
    /// network work ahead of (and around) the split.
    fn emit(&self, progress: ReviewProgress) {
        let _ = self.0.unbounded_send(progress);
    }
}

impl SplitObserver for MpscObserver {
    fn on_event(&self, event: &SplitEvent) {
        self.emit(ReviewProgress::Split(event.clone()));
    }
}

/// What [`review_refs`] answers: the diff's refs, the fingerprint
/// baseline, the leftover baseline, and the breadcrumb.
type ReviewRefs = (Option<String>, String, Option<String>, Option<usize>);

/// The refs, the fingerprint baseline, the leftover baseline, and the
/// breadcrumb for `target`.
///
/// The fingerprint is taken before the split: whatever the repo does
/// afterwards, the watcher sees the move against this baseline. A
/// fingerprint that cannot be read leaves the review unwatched rather
/// than failing it — the split is its substance. The leftover baseline
/// is the staged review's copy of the same stance: the count as it
/// stood when the split ran, `None` when the read failed.
///
/// A pull request's two network reads — the base check's `ls-remote`
/// and the head's fetch — ride side by side on the blocking pool: they
/// weigh different refs, neither waits on the other, and the round
/// trips overlap. The base check keeps the precedence it held when the
/// two ran in series: a base the checkout has not fetched refuses the
/// review whatever the head fetch stood.
async fn review_refs(
    repo: &std::path::Path,
    target: &ReviewTarget,
    observer: &MpscObserver,
) -> Result<ReviewRefs, ReviewFailure> {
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
            Ok((Some(merge_base), branch.clone(), fingerprint, None))
        }
        ReviewTarget::WorkingTree => {
            let fingerprint = match git::working_tree_fingerprint(repo) {
                Ok(fingerprint) => Some(fingerprint),
                Err(err) => {
                    tracing::warn!("the staged fingerprint could not be read: {err}");
                    None
                }
            };
            let leftovers = git::unstaged_file_count(repo).ok();
            Ok((None, "HEAD".to_owned(), fingerprint, leftovers))
        }
        ReviewTarget::PullRequest {
            number,
            title: _,
            base,
        } => {
            // The base: the PR's base branch when the checkout
            // carries it, the default branch otherwise — a local read,
            // stood before the two network reads race.
            let base_ref = pr_base_ref(repo, base)?;
            if !base.is_empty() {
                observer.emit(ReviewProgress::CheckingBase {
                    branch: base.clone(),
                });
            }
            // The head: GitHub's pull ref for the PR — the fork's
            // head commit included — fetched into rediff's own ref
            // and resolved to its commit.
            observer.emit(ReviewProgress::FetchingPullHead { number: *number });
            let number = *number;
            let (base_check, head) = tokio::join!(
                tokio::task::spawn_blocking({
                    let repo = repo.to_path_buf();
                    let base = base.clone();
                    let base_ref = base_ref.clone();
                    move || ensure_base_fetched(&repo, number, &base, &base_ref)
                }),
                tokio::task::spawn_blocking({
                    let repo = repo.to_path_buf();
                    move || git::fetch_pull_ref(&repo, git::GITHUB_REMOTE, number)
                }),
            );
            // The base check's verdict answers first: a base the
            // checkout has not fetched refuses the review before the
            // head matters — the block pane's standing, as it ever was.
            base_check.map_err(|err| {
                ReviewFailure::Other(format!("the base-branch check was lost: {err}"))
            })??;
            let head = head
                .map_err(|err| ReviewFailure::Other(format!("the head fetch was lost: {err}")))?
                .map_err(|err| {
                    ReviewFailure::Other(format!(
                        "cannot fetch the head of pull request #{number}: {err}"
                    ))
                })?;
            let merge_base = git::merge_base(repo, &head, &base_ref).map_err(|err| {
                format!(
                    "cannot find the branching point between pull request #{number} and \
                     `{base}`: {err}"
                )
            })?;
            Ok((Some(merge_base), head.clone(), Some(head), None))
        }
    }
}

/// The base of a pull-request review: the PR's base branch as the
/// checkout carries it — `origin/<base>` — the default branch when
/// the checkout has no such remote ref.
fn pr_base_ref(repo: &std::path::Path, base: &str) -> Result<String, String> {
    if !base.is_empty() {
        let candidate = format!("refs/remotes/{}/{base}", git::GITHUB_REMOTE);
        if git::rev_parse_commit(repo, &candidate)
            .map_err(|err| err.to_string())?
            .is_some()
        {
            return Ok(candidate);
        }
    }
    git::default_branch_ref(repo).map_err(|err| format!("cannot resolve the default branch: {err}"))
}

/// Refuse a pull-request review whose base branch the checkout has
/// not fully fetched: the remote's tip for the PR's base branch must
/// equal the commit the local ref names. A base the remote has
/// outlived weighs the head against a branching point that no longer
/// exists — the split would ride changes that are not the PR's, or
/// hide the PR's own behind them — so the review stands until the
/// fetch lands the base.
fn ensure_base_fetched(
    repo: &std::path::Path,
    number: u64,
    base: &str,
    base_ref: &str,
) -> Result<(), ReviewFailure> {
    // No base branch named by the PR: the default branch stands in,
    // and there is no remote branch to weigh it against.
    if base.is_empty() {
        return Ok(());
    }
    let remote = git::GITHUB_REMOTE;
    let remote_tip = git::remote_branch_tip(repo, remote, base).map_err(|err| {
        format!("cannot check the base branch `{base}` against `{remote}`: {err}")
    })?;
    // The remote carries no such branch — deleted after the PR
    // opened, say: nothing to weigh the local base against, and the
    // review stands on what the checkout has.
    let Some(remote_tip) = remote_tip else {
        return Ok(());
    };
    let local_tip = git::rev_parse_commit(repo, base_ref)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| format!("the base ref `{base_ref}` does not exist in the checkout"))?;
    if local_tip != remote_tip {
        return Err(ReviewFailure::BaseNotFetched {
            base: base.to_owned(),
            message: format!(
                "pull request #{number} cannot be reviewed yet — the base branch \
                 `{base}` has changes that have not been fetched from `{remote}`; \
                 `git fetch {remote} {base}` lands them"
            ),
        });
    }
    Ok(())
}

/// A review flow's answer as the outcome the screen reads: the base
/// block answers as its own outcome — the screen offers its fetch as
/// a button — every other failure as the plain error.
fn review_outcome(result: Result<ReviewResult, ReviewFailure>) -> Outcome {
    match result {
        Ok(result) => Outcome::Review(Ok(result)),
        Err(ReviewFailure::Other(message)) => Outcome::Review(Err(message)),
        Err(ReviewFailure::BaseNotFetched { base, message }) => {
            Outcome::ReviewBlocked { message, base }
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
    flow: impl std::future::Future<Output = Result<ReviewResult, ReviewFailure>>,
) -> Result<ReviewResult, ReviewFailure> {
    // Biased, cancel first: a fired cancel wins over a flow completing
    // in the same instant — the reviewer's intent stands, and the
    // result it would have landed is discarded by the page's guards
    // anyway.
    tokio::select! {
        biased;
        () = cancel.wait_cancelled() => Err("the split was cancelled".to_owned().into()),
        result = flow => result,
    }
}

/// The review flow for a target, optionally steered by a reviewer
/// comment and a one-time context-mode override (`None` stands with
/// the configured mode). The target picks the splitter and the refs:
/// staged reviews run on the main splitter (`None` → `HEAD`, the
/// index), branch reviews on the worktree splitter (`merge_base` →
/// branch).
///
/// Before splitting, the language servers this diff needs are
/// ensured — a config rewrite rebuilds both splitters on their
/// existing repos. The servers stand across reviews: leaving a diff
/// does not stop them, so the next review rides warm processes.
///
/// `from_cache` says whether an unchanged diff may be served by the
/// split cache: a review may — the stored chunks stand, the worktree
/// moves to the reviewed tip, and the servers start — while a
/// regeneration may not, having asked for a fresh grouping. Either
/// way, a split that runs stands in the cache under its diff's hash.
async fn review(
    session: &mut ProjectSession,
    target: &ReviewTarget,
    comment: Option<&str>,
    context_mode: Option<ContextMode>,
    from_cache: bool,
    progress: fmpsc::UnboundedSender<ReviewProgress>,
    notices: &fmpsc::UnboundedSender<Notice>,
) -> Result<ReviewResult, ReviewFailure> {
    let observer = MpscObserver(progress);

    // The refs, the fingerprint baseline, and the leftover baseline for
    // the target.
    observer.emit(ReviewProgress::ResolvingRefs);
    let (from_ref, to_ref, fingerprint, leftovers) =
        review_refs(&session.repo, target, &observer).await?;

    // The servers this review needs: installed where missing, and
    // the config rewritten to point at the managed copies. A rewrite
    // stops the running servers and rebuilds both splitters — one
    // config shape for the project.
    observer.emit(ReviewProgress::EnsuringLanguageServers);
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
        session.main =
            Splitter::new(&session.repo, config.clone()).with_checkout(session.repo.clone());
        session.branch =
            Splitter::new(&session.worktree, config.clone()).with_checkout(session.repo.clone());
        session.config = config;
    }

    // The diff the review stands on, fetched once up front: its hash
    // is the cache key. The split re-fetches it on a miss — the hash
    // is worth the extra git read — while on a hit the fetch is the
    // review's only git work.
    let diff_root = if target.uses_worktree() {
        &session.worktree
    } else {
        &session.repo
    };
    observer.emit(ReviewProgress::ComputingDiff);
    let diff =
        git::get_diff(diff_root, from_ref.as_deref(), &to_ref).map_err(|err| err.to_string())?;
    let diff_hash = cache::splits::diff_hash(&diff);

    // The fast path: this exact diff was split before and its chunks
    // stand. What the cached review still owes: the worktree moves to
    // the reviewed tip — the servers and the peek sheets read files
    // from it — and the language servers the diff needs start.
    if from_cache
        && let Some(chunks) = cache::splits::lookup(
            session.cache_dir.as_deref(),
            &session.repo,
            target,
            &diff_hash,
        )
    {
        tracing::debug!("the split cache served {target:?} @ {diff_hash}");
        observer.emit(ReviewProgress::CacheHit);
        if from_ref.is_some() {
            observer.emit(ReviewProgress::UpdatingWorktree);
            git::detached_checkout(diff_root, &to_ref).map_err(|err| err.to_string())?;
        }
        let files: Vec<&std::path::Path> = file_names.iter().map(std::path::Path::new).collect();
        let client = if target.uses_worktree() {
            session.branch.lsp()
        } else {
            session.main.lsp()
        };
        client.prewarm(&files, Some(&observer)).await;
        observer.on_event(&SplitEvent::Completed);
        return Ok(ReviewResult {
            chunks,
            fingerprint,
            leftovers,
        });
    }
    if from_cache {
        tracing::debug!("the split cache holds nothing for {target:?} @ {diff_hash} — splitting");
        observer.emit(ReviewProgress::CacheMiss);
    }

    let splitter = if target.uses_worktree() {
        &mut session.branch
    } else {
        &mut session.main
    };
    let chunks = splitter
        .split(
            from_ref.as_deref(),
            &to_ref,
            MAX_SPLIT_ATTEMPTS,
            comment,
            context_mode,
            Some(&observer),
        )
        .await
        .map_err(|err| err.to_string())?;
    // The fresh split stands in the cache: the next review of this
    // same diff is served it whole.
    cache::splits::store(
        session.cache_dir.as_deref(),
        &session.repo,
        target,
        &diff_hash,
        &chunks,
    );

    Ok(ReviewResult {
        chunks,
        fingerprint,
        leftovers,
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use secrecy::SecretString;

    use super::*;
    use crate::testutil::{head, raw_checkout, repo_with_branches, run_git};
    use rediff_core::config::{ContextMode, LLMApiType, LLMConfig, LspTimeouts, LspWarmup};

    /// A current-thread runtime for the worker's tests — the shape the
    /// worker itself rides, minus the thread. The [`github`] and
    /// [`peek`] tests ride it too.
    pub(super) fn runtime() -> tokio::runtime::Runtime {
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
                api_type: LLMApiType::default(),
                base_url: "http://127.0.0.1:9/v1".to_owned(),
                reasoning: rig::completion::Effort::Low,
                api_key: SecretString::from("test-key"),
                model: "test-model".to_owned(),
                temperature: None,
                context_mode: ContextMode::default(),
            },
            lsp: HashMap::new(),
            lsp_timeouts: LspTimeouts::default(),
            lsp_warmup: LspWarmup::default(),
        }
    }

    /// A session opened on `dir` with the test cache: the flow tests'
    /// own, and the [`github`] and [`peek`] tests' stage too.
    pub(super) fn open(dir: &std::path::Path) -> ProjectSession {
        let mut session: Option<ProjectSession> = None;
        let (progress_tx, _progress_rx) = fmpsc::unbounded::<OpenProgress>();
        match open_project(&runtime(), &mut session, dir, dummy_config(), &progress_tx) {
            Outcome::Project(Ok(_)) => {
                let mut session = session.expect("a session was built");
                // Tests never touch the real store: the cache directory
                // lives under the test's own directory, gone with it.
                session.cache_dir = Some(dir.join("rediff-test-cache"));
                session
            }
            Outcome::Project(Err(err)) => panic!("open failed: {err}"),
            _ => panic!("unexpected outcome"),
        }
    }

    /// A session whose split cache stands in a temp directory beside
    /// the repo: a cache file inside the reviewed tree would be staged
    /// by the next `git add -A` and ride every diff after it. The
    /// returned directory keeps the cache alive for the test's run.
    fn open_with_cache(repo: &std::path::Path) -> (ProjectSession, tempfile::TempDir) {
        let mut session = open(repo);
        let cache_dir = tempfile::tempdir().expect("tempdir");
        session.cache_dir = Some(cache_dir.path().to_path_buf());
        (session, cache_dir)
    }

    /// A review target on the `feature` branch.
    fn feature_target() -> ReviewTarget {
        ReviewTarget::Branch {
            branch: "feature".to_owned(),
        }
    }

    /// Everything a dispatch's progress channel carries so far — the
    /// events a review emitted, in order.
    fn drain_events(rx: &mut fmpsc::UnboundedReceiver<ReviewProgress>) -> Vec<ReviewProgress> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    /// A repo whose `feature` branch carries a binary commit off `main`
    /// — a mechanical diff, so the split never reaches the (unreachable)
    /// dummy model.
    fn repo_with_feature_blob() -> tempfile::TempDir {
        let dir = repo_with_branches();
        let repo = dir.path();
        raw_checkout(repo, "feature");
        std::fs::write(repo.join("blob.bin"), [0u8, 1, 2, 3]).expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "feature blob"]);
        raw_checkout(repo, "main");
        dir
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

        let (mut session, _cache_dir) = open_with_cache(repo);
        let (progress_tx, _progress_rx) = fmpsc::unbounded::<ReviewProgress>();
        let (notices_tx, _notices_rx) = fmpsc::unbounded::<Notice>();
        let result = runtime()
            .block_on(review(
                &mut session,
                &ReviewTarget::WorkingTree,
                None,
                None,
                true,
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

        teardown_session(&runtime(), session);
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

        let (mut session, _cache_dir) = open_with_cache(repo);
        let (progress_tx, _progress_rx) = fmpsc::unbounded::<ReviewProgress>();
        let (notices_tx, _notices_rx) = fmpsc::unbounded::<Notice>();
        let result = runtime()
            .block_on(review(
                &mut session,
                &ReviewTarget::Branch {
                    branch: "feature".to_owned(),
                },
                None,
                None,
                true,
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

        teardown_session(&runtime(), session);
    }

    /// A branch review whose content has not moved is served by the
    /// split cache: the first review splits, the second stands on the
    /// stored chunks — no parse, no model, only the servers start —
    /// and content that moved discards the entry and re-splits.
    #[test]
    fn an_unchanged_branch_review_is_served_from_the_cache() {
        let dir = repo_with_feature_blob();
        let repo = dir.path();
        let (mut session, _cache_dir) = open_with_cache(repo);
        let target = feature_target();
        let (progress_tx, mut progress_rx) = fmpsc::unbounded::<ReviewProgress>();
        let (notices_tx, _notices_rx) = fmpsc::unbounded::<Notice>();

        // The first review: the split runs — the parse event stands.
        let first = runtime()
            .block_on(review(
                &mut session,
                &target,
                None,
                None,
                true,
                progress_tx.clone(),
                &notices_tx,
            ))
            .expect("the first review");
        let first_events = drain_events(&mut progress_rx);
        assert!(
            first_events.contains(&ReviewProgress::Split(SplitEvent::ParsingDiff)),
            "the split ran: {first_events:?}"
        );

        // The second: the cache serves it — the phases report whole,
        // the split's own events standing out of it.
        let second = runtime()
            .block_on(review(
                &mut session,
                &target,
                None,
                None,
                true,
                progress_tx.clone(),
                &notices_tx,
            ))
            .expect("the cached review");
        assert_eq!(second.chunks, first.chunks, "the stored chunks stand");
        let second_events = drain_events(&mut progress_rx);
        assert_eq!(
            second_events,
            vec![
                ReviewProgress::ResolvingRefs,
                ReviewProgress::EnsuringLanguageServers,
                ReviewProgress::ComputingDiff,
                ReviewProgress::CacheHit,
                ReviewProgress::UpdatingWorktree,
                ReviewProgress::Split(SplitEvent::Completed),
            ],
            "the cached review reports its phases whole: {second_events:?}"
        );

        // The content moves: the entry no longer matches — the split
        // runs again. The moved blob keeps a NUL byte: binary on both
        // sides, so the diff stays mechanical and the model stays out.
        raw_checkout(repo, "feature");
        std::fs::write(repo.join("blob.bin"), [4u8, 0, 5, 6]).expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "feature blob, moved"]);
        raw_checkout(repo, "main");
        runtime()
            .block_on(review(
                &mut session,
                &target,
                None,
                None,
                true,
                progress_tx,
                &notices_tx,
            ))
            .expect("the re-split review");
        let third_events = drain_events(&mut progress_rx);
        assert!(
            third_events.contains(&ReviewProgress::Split(SplitEvent::ParsingDiff)),
            "moved content re-splits: {third_events:?}"
        );

        teardown_session(&runtime(), session);
    }

    /// A regeneration never reads the cache: even an unchanged diff
    /// re-splits — the parse event is the proof — while its fresh
    /// result stands in the cache for the next review.
    #[test]
    fn a_regeneration_re_splits_an_unchanged_diff() {
        let dir = repo_with_branches();
        let repo = dir.path();
        std::fs::write(repo.join("blob.bin"), [0u8, 1, 2, 3]).expect("write");
        run_git(repo, &["add", "blob.bin"]);

        let (mut session, _cache_dir) = open_with_cache(repo);
        let target = ReviewTarget::WorkingTree;
        let (progress_tx, mut progress_rx) = fmpsc::unbounded::<ReviewProgress>();
        let (notices_tx, _notices_rx) = fmpsc::unbounded::<Notice>();

        // The review: the split runs and stands in the cache.
        runtime()
            .block_on(review(
                &mut session,
                &target,
                None,
                None,
                true,
                progress_tx.clone(),
                &notices_tx,
            ))
            .expect("the review");
        let review_events = drain_events(&mut progress_rx);
        assert!(
            review_events.contains(&ReviewProgress::Split(SplitEvent::ParsingDiff)),
            "the review split: {review_events:?}"
        );

        // The regeneration: the cache is bypassed — it re-splits.
        runtime()
            .block_on(review(
                &mut session,
                &target,
                None,
                None,
                false,
                progress_tx.clone(),
                &notices_tx,
            ))
            .expect("the regeneration");
        let regen_events = drain_events(&mut progress_rx);
        assert!(
            regen_events.contains(&ReviewProgress::Split(SplitEvent::ParsingDiff)),
            "the regeneration re-split despite the cache: {regen_events:?}"
        );

        // The review after it: served by what the regeneration stored.
        runtime()
            .block_on(review(
                &mut session,
                &target,
                None,
                None,
                true,
                progress_tx,
                &notices_tx,
            ))
            .expect("the cached review");
        let cached_events = drain_events(&mut progress_rx);
        assert_eq!(
            cached_events,
            vec![
                ReviewProgress::ResolvingRefs,
                ReviewProgress::EnsuringLanguageServers,
                ReviewProgress::ComputingDiff,
                ReviewProgress::CacheHit,
                ReviewProgress::Split(SplitEvent::Completed),
            ],
            "the regeneration's result stands in the cache: {cached_events:?}"
        );

        teardown_session(&runtime(), session);
    }

    /// The staged target rides the same cache: unchanged staged content
    /// is served whole — no checkout moves, the tree stands as it is —
    /// only the servers start.
    #[test]
    fn an_unchanged_staged_review_is_served_from_the_cache() {
        let dir = repo_with_branches();
        let repo = dir.path();
        std::fs::write(repo.join("blob.bin"), [0u8, 1, 2, 3]).expect("write");
        run_git(repo, &["add", "blob.bin"]);

        let (mut session, _cache_dir) = open_with_cache(repo);
        let target = ReviewTarget::WorkingTree;
        let (progress_tx, mut progress_rx) = fmpsc::unbounded::<ReviewProgress>();
        let (notices_tx, _notices_rx) = fmpsc::unbounded::<Notice>();

        runtime()
            .block_on(review(
                &mut session,
                &target,
                None,
                None,
                true,
                progress_tx.clone(),
                &notices_tx,
            ))
            .expect("the first review");
        let first_events = drain_events(&mut progress_rx);
        assert!(
            first_events.contains(&ReviewProgress::Split(SplitEvent::ParsingDiff)),
            "the split ran: {first_events:?}"
        );

        runtime()
            .block_on(review(
                &mut session,
                &target,
                None,
                None,
                true,
                progress_tx,
                &notices_tx,
            ))
            .expect("the cached review");
        let cached_events = drain_events(&mut progress_rx);
        assert_eq!(
            cached_events,
            vec![
                ReviewProgress::ResolvingRefs,
                ReviewProgress::EnsuringLanguageServers,
                ReviewProgress::ComputingDiff,
                ReviewProgress::CacheHit,
                ReviewProgress::Split(SplitEvent::Completed),
            ],
            "the staged review is served whole: {cached_events:?}"
        );

        teardown_session(&runtime(), session);
    }

    /// Reconfiguring drops the project's cached splits: they were
    /// computed under the old config, and the next review splits fresh.
    #[test]
    fn reconfiguring_drops_the_projects_cached_splits() {
        let dir = repo_with_branches();
        let (session, _cache_dir) = open_with_cache(dir.path());
        let target = feature_target();
        cache::splits::store(
            session.cache_dir.as_deref(),
            &session.repo,
            &target,
            "some-hash",
            &[SplitChunk {
                title: "stored".to_owned(),
                diff: String::new(),
                diff_without_tests: String::new(),
                diff_only_tests: String::new(),
                hunk_ids: vec![],
                test_hunks: vec![],
            }],
        );
        assert!(
            cache::splits::lookup(
                session.cache_dir.as_deref(),
                &session.repo,
                &target,
                "some-hash",
            )
            .is_some(),
            "the entry stands before the reconfigure"
        );

        // reconfigure takes the session by its Option — the standing
        // shape the worker's loop holds.
        let mut held = Some(session);
        reconfigure(&runtime(), &mut held, dummy_config());
        let session = held.expect("the session stands through a reconfigure");

        assert!(
            cache::splits::lookup(
                session.cache_dir.as_deref(),
                &session.repo,
                &target,
                "some-hash",
            )
            .is_none(),
            "the reconfigure dropped the project's entries"
        );
        teardown_session(&runtime(), session);
    }

    /// Reconfiguring carries the new config into the session: an
    /// auto-install reads the config from there, and the old one must
    /// not stand under it.
    #[test]
    fn reconfiguring_carries_the_new_config_into_the_session() {
        let dir = repo_with_branches();
        let mut held = Some(open(dir.path()));

        let mut config = dummy_config();
        config.llm.model = "new-model".to_owned();
        reconfigure(&runtime(), &mut held, config);

        let session = held.as_ref().expect("the session stands");
        assert_eq!(
            session.config.llm.model, "new-model",
            "the session carries the config Settings just wrote"
        );
        teardown_session(&runtime(), held.expect("the session stands"));
    }

    #[test]
    fn the_branch_fingerprint_tracks_the_tip() {
        let dir = repo_with_branches();
        let repo = dir.path();
        let first = repo_state(
            repo,
            &ReviewTarget::Branch {
                branch: "feature".to_owned(),
            },
        )
        .expect("state")
        .fingerprint
        .expect("tip");
        assert_eq!(first.len(), 40, "a sha1");

        raw_checkout(repo, "feature");
        std::fs::write(repo.join("feature.txt"), "mine\n").expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "feature work"]);
        raw_checkout(repo, "main");

        let moved = repo_state(
            repo,
            &ReviewTarget::Branch {
                branch: "feature".to_owned(),
            },
        )
        .expect("state")
        .fingerprint
        .expect("tip");
        assert_ne!(moved, first);
    }

    #[test]
    fn the_working_tree_state_reads_the_index_and_the_leftovers() {
        let dir = repo_with_branches();
        let repo = dir.path();
        let clean = repo_state(repo, &ReviewTarget::WorkingTree).expect("state");
        // A clean tree: the digest stands, no leftovers.
        assert!(clean.fingerprint.is_some());
        assert_eq!(clean.leftovers, Some(0));

        // An unstaged untracked file: a leftover — the count reads it,
        // the staged digest stands (the index never moved).
        std::fs::write(repo.join("loose.txt"), "wip\n").expect("write");
        let loose = repo_state(repo, &ReviewTarget::WorkingTree).expect("state");
        assert_eq!(loose.leftovers, Some(1));
        assert_eq!(loose.fingerprint, clean.fingerprint);

        // Staging it: the digest moves — the index carries the file
        // now — and the leftovers empty.
        run_git(repo, &["add", "loose.txt"]);
        let staged = repo_state(repo, &ReviewTarget::WorkingTree).expect("state");
        assert_eq!(staged.leftovers, Some(0));
        assert_ne!(staged.fingerprint, loose.fingerprint);
    }

    /// A clone carrying a GitHub-style pull request: the origin holds
    /// `refs/pull/1/head` at the tip of its `feature` branch — the
    /// shape GitHub mirrors every pull request's head into — and the
    /// feature commit carries a binary blob, so the diff stays
    /// mechanical and the model stays out. Returns the origin and the
    /// clone; both must outlive the test's run — the clone fetches
    /// from the origin.
    fn repo_with_pull_request() -> (tempfile::TempDir, tempfile::TempDir) {
        let origin = tempfile::tempdir().expect("tempdir");
        let origin_repo = origin.path();
        run_git(origin_repo, &["init", "-q", "-b", "main"]);
        std::fs::write(origin_repo.join("base.txt"), "base\n").expect("write");
        run_git(origin_repo, &["add", "-A"]);
        run_git(origin_repo, &["commit", "-qm", "base"]);
        run_git(origin_repo, &["checkout", "-qb", "feature"]);
        std::fs::write(origin_repo.join("blob.bin"), [0u8, 1, 2, 3]).expect("write");
        run_git(origin_repo, &["add", "-A"]);
        run_git(origin_repo, &["commit", "-qm", "feature blob"]);
        let tip = head(origin_repo);
        run_git(origin_repo, &["update-ref", "refs/pull/1/head", &tip]);
        // Back on `main`: the clone follows the origin's HEAD.
        run_git(origin_repo, &["checkout", "-q", "main"]);

        let work = tempfile::tempdir().expect("tempdir");
        run_git(
            work.path(),
            &["clone", "-q", origin_repo.to_str().expect("utf8 path"), "."],
        );
        (origin, work)
    }

    /// A pull-request target on the fixture's PR #1.
    fn pr_target(number: u64) -> ReviewTarget {
        ReviewTarget::PullRequest {
            number,
            title: "Add a blob".to_owned(),
            base: "main".to_owned(),
        }
    }

    #[test]
    fn a_pull_request_reviews_against_its_bases_branching_point() {
        let (_origin, work) = repo_with_pull_request();
        let repo = work.path();
        let (mut session, _cache_dir) = open_with_cache(repo);
        let target = pr_target(1);
        let (progress_tx, _progress_rx) = fmpsc::unbounded::<ReviewProgress>();
        let (notices_tx, _notices_rx) = fmpsc::unbounded::<Notice>();

        let result = runtime()
            .block_on(review(
                &mut session,
                &target,
                None,
                None,
                true,
                progress_tx,
                &notices_tx,
            ))
            .expect("the pull-request review");
        // The head's commit rides the diff — fetched from the pull
        // ref, the branching point against the base found.
        assert_eq!(result.chunks.len(), 1);
        assert!(
            result.chunks[0].diff.contains("blob.bin"),
            "{}",
            result.chunks[0].diff
        );

        // The fingerprint is the fetched head's commit — and stands
        // still until a re-fetch moves it.
        let fingerprint = result.fingerprint.expect("a fingerprint");
        assert_eq!(fingerprint.len(), 40, "a sha1");
        assert_eq!(
            repo_state(repo, &target)
                .expect("state")
                .fingerprint
                .as_deref(),
            Some(fingerprint.as_str())
        );
        teardown_session(&runtime(), session);
    }

    #[test]
    fn the_pull_request_base_prefers_the_named_branch() {
        let (_origin, work) = repo_with_pull_request();
        // The base branch the clone carries stands as named…
        assert_eq!(
            pr_base_ref(work.path(), "main").expect("the base"),
            "refs/remotes/origin/main"
        );
        // …and a base branch it does not carry falls back to the
        // default branch.
        assert_eq!(
            pr_base_ref(work.path(), "no-such-branch").expect("the fallback"),
            "refs/remotes/origin/main"
        );
        // An unnamed base goes straight to the default.
        assert_eq!(
            pr_base_ref(work.path(), "").expect("the fallback"),
            "refs/remotes/origin/main"
        );
    }

    #[test]
    fn the_base_check_weighs_the_local_ref_against_the_remotes_tip() {
        let (origin, work) = repo_with_pull_request();
        let repo = work.path();
        // The clone's `origin/main` matches the remote: fresh, and
        // the review stands.
        ensure_base_fetched(repo, 1, "main", "refs/remotes/origin/main").expect("fresh");
        // A branch the remote does not carry names nothing to weigh
        // against — the local base stands unchecked.
        ensure_base_fetched(repo, 1, "no-such-branch", "refs/remotes/origin/main")
            .expect("the absent branch passes");
        // No base named: the default stands, unchecked.
        ensure_base_fetched(repo, 1, "", "refs/remotes/origin/main").expect("the unnamed base");

        // The remote's `main` moves ahead and the clone never
        // fetches it: stale — the review refuses, naming the branch
        // and the fetch that lands it.
        std::fs::write(origin.path().join("base.txt"), "moved on\n").expect("write");
        run_git(origin.path(), &["commit", "-aqm", "main moves"]);
        let err = ensure_base_fetched(repo, 1, "main", "refs/remotes/origin/main")
            .expect_err("the unfetched base refuses");
        match err {
            ReviewFailure::BaseNotFetched { base, message } => {
                assert_eq!(base, "main");
                assert!(message.contains("git fetch origin main"), "{message}");
            }
            ReviewFailure::Other(message) => {
                panic!("the block must name the base branch: {message:?}")
            }
        }
    }

    #[test]
    fn an_unreachable_remote_fails_the_base_check() {
        let dir = repo_with_branches();
        let repo = dir.path();
        // An origin that is no repository: the check fails loudly
        // rather than passing silently.
        let ghost = tempfile::tempdir().expect("tempdir");
        let not_a_repo = ghost.path().join("no-repo-here");
        run_git(
            repo,
            &[
                "remote",
                "add",
                "origin",
                not_a_repo.to_str().expect("utf8 path"),
            ],
        );
        let err = ensure_base_fetched(repo, 1, "main", "refs/heads/main")
            .expect_err("the unreachable remote fails");
        match err {
            ReviewFailure::Other(message) => {
                assert!(
                    message.contains("cannot check the base branch"),
                    "{message}"
                );
            }
            ReviewFailure::BaseNotFetched { .. } => {
                panic!("an unreachable remote is no base block")
            }
        }
    }

    /// The reviewer's exact complaint as a test: the origin's base
    /// branch moves ahead and the clone never fetches it — the
    /// review refuses to weigh the pull request against a base the
    /// remote has outlived, and opens once the fetch lands.
    #[test]
    fn a_pull_request_against_an_unfetched_base_is_refused_until_fetched() {
        let (origin, work) = repo_with_pull_request();
        let repo = work.path();
        // The origin's `main` moves ahead — the clone's `origin/main`
        // stays where the clone left it.
        std::fs::write(origin.path().join("base.txt"), "moved on\n").expect("write");
        run_git(origin.path(), &["commit", "-aqm", "main moves"]);

        let (mut session, _cache_dir) = open_with_cache(repo);
        let target = pr_target(1);
        let (progress_tx, _progress_rx) = fmpsc::unbounded::<ReviewProgress>();
        let (notices_tx, _notices_rx) = fmpsc::unbounded::<Notice>();
        let err = runtime()
            .block_on(review(
                &mut session,
                &target,
                None,
                None,
                true,
                progress_tx.clone(),
                &notices_tx,
            ))
            .expect_err("the unfetched base refuses the review");
        match err {
            ReviewFailure::BaseNotFetched { base, message } => {
                assert_eq!(base, "main");
                assert!(message.contains("git fetch origin main"), "{message}");
            }
            ReviewFailure::Other(message) => {
                panic!("the block must name the base branch: {message:?}")
            }
        }

        // The fetch button's own remedy lands the base — the review
        // opens on it.
        git::fetch_branch(repo, git::GITHUB_REMOTE, "main").expect("the fetch");
        let result = runtime()
            .block_on(review(
                &mut session,
                &target,
                None,
                None,
                true,
                progress_tx,
                &notices_tx,
            ))
            .expect("the review after the fetch");
        assert_eq!(result.chunks.len(), 1);
        assert!(
            result.chunks[0].diff.contains("blob.bin"),
            "{}",
            result.chunks[0].diff
        );
        teardown_session(&runtime(), session);
    }

    /// The two network reads ride side by side: a pull request whose
    /// head ref the origin does not carry stands the base check and
    /// fails the head fetch — the review refuses with the head's
    /// complaint, the block pane's standing untouched.
    #[test]
    fn a_pull_request_with_no_head_ref_refuses_with_the_heads_complaint() {
        let (_origin, work) = repo_with_pull_request();
        let repo = work.path();
        let (mut session, _cache_dir) = open_with_cache(repo);
        // PR #2: the origin carries no `refs/pull/2/head` — the base
        // check stands (`main` is fetched whole), the head fetch
        // cannot land.
        let target = pr_target(2);
        let (progress_tx, _progress_rx) = fmpsc::unbounded::<ReviewProgress>();
        let (notices_tx, _notices_rx) = fmpsc::unbounded::<Notice>();
        let err = runtime()
            .block_on(review(
                &mut session,
                &target,
                None,
                None,
                true,
                progress_tx,
                &notices_tx,
            ))
            .expect_err("the headless pull request refuses the review");
        match err {
            ReviewFailure::Other(message) => {
                assert!(
                    message.contains("cannot fetch the head of pull request #2"),
                    "{message}"
                );
            }
            ReviewFailure::BaseNotFetched { .. } => {
                panic!("a fetched base is no base block");
            }
        }
        teardown_session(&runtime(), session);
    }

    /// The base check keeps its precedence when the two reads run side
    /// by side and both fail: a base the checkout has not fetched
    /// refuses the review whatever the head fetch stood — the block
    /// pane's standing, as it ever was.
    #[test]
    fn the_base_block_wins_when_both_pull_request_reads_fail() {
        let (origin, work) = repo_with_pull_request();
        let repo = work.path();
        // The origin's `main` moves ahead — the clone never fetches
        // it — and PR #2 carries no head ref either.
        std::fs::write(origin.path().join("base.txt"), "moved on\n").expect("write");
        run_git(origin.path(), &["commit", "-aqm", "main moves"]);

        let (mut session, _cache_dir) = open_with_cache(repo);
        let target = pr_target(2);
        let (progress_tx, _progress_rx) = fmpsc::unbounded::<ReviewProgress>();
        let (notices_tx, _notices_rx) = fmpsc::unbounded::<Notice>();
        let err = runtime()
            .block_on(review(
                &mut session,
                &target,
                None,
                None,
                true,
                progress_tx,
                &notices_tx,
            ))
            .expect_err("the unfetched base refuses the review");
        match err {
            ReviewFailure::BaseNotFetched { base, message } => {
                assert_eq!(base, "main");
                assert!(message.contains("git fetch origin main"), "{message}");
            }
            ReviewFailure::Other(message) => {
                panic!("the block must name the base branch, not the head: {message:?}");
            }
        }
        teardown_session(&runtime(), session);
    }

    #[test]
    fn the_pull_request_fingerprint_tracks_the_fetched_head() {
        let (_origin, work) = repo_with_pull_request();
        let repo = work.path();
        let target = pr_target(1);
        // Before the first fetch: nothing to compare against.
        assert_eq!(repo_state(repo, &target).expect("state").fingerprint, None);
        // The fetch lands the head…
        git::fetch_pull_ref(repo, "origin", 1).expect("the fetch");
        let fingerprint = repo_state(repo, &target)
            .expect("state")
            .fingerprint
            .expect("tip");
        assert_eq!(fingerprint.len(), 40, "a sha1");
        // …and the ref stands still until a re-fetch moves it.
        assert_eq!(
            repo_state(repo, &target).expect("state").fingerprint,
            Some(fingerprint)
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
        // The staged file is no leftover — everything sits in the
        // index already.
        assert_eq!(info.unstaged, Some(0));
    }

    #[test]
    fn the_project_info_carries_the_uncommitted_leftovers() {
        let dir = repo_with_branches();
        let repo = dir.path();
        // A clean tree: nothing outside the index.
        assert_eq!(project_info(repo).expect("info").unstaged, Some(0));

        std::fs::write(repo.join("tracked.txt"), "base\n").expect("write");
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-qm", "base"]);

        // An unstaged edit and an untracked file: two leftovers —
        // the staged row's own stats do not count them, they stand
        // outside the index.
        std::fs::write(repo.join("tracked.txt"), "changed\n").expect("write");
        std::fs::write(repo.join("loose.txt"), "fresh\n").expect("write");
        let info = project_info(repo).expect("info");
        assert_eq!(info.unstaged, Some(2));
        assert_eq!(
            info.working_tree, None,
            "the leftovers are not staged — the staged row stays hidden"
        );
    }

    /// A review result stub for the race tests: the flow's own outcome
    /// never matters — only which side of the race wins.
    fn stub_result() -> ReviewResult {
        ReviewResult {
            chunks: Vec::new(),
            fingerprint: None,
            leftovers: None,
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

    /// A drain regression: a queued hover must never drop a peek. The
    /// click's answer blocks a waiting sheet while the docs under the
    /// pointer supersede themselves within milliseconds — yet both once
    /// rode the same class, and the drain (latest wins) took the click
    /// out whenever a hover event had landed behind it. The peek must
    /// survive from either direction: picked up first, or landing
    /// behind the hover it supersedes.
    #[test]
    fn a_queued_hover_never_drops_a_peek() {
        let peek = || Job::Peek {
            target: ReviewTarget::WorkingTree,
            file: PathBuf::from("a.rs"),
            line: 0,
            character: 0,
            reply: oneshot::channel().0,
        };
        let hover = || Job::Hover {
            target: ReviewTarget::WorkingTree,
            file: PathBuf::from("a.rs"),
            line: 0,
            character: 0,
            reply: oneshot::channel().0,
        };
        // The peek is picked up; the hover event lands while it waits —
        // the drain must keep the peek.
        let (tx, rx) = mpsc::channel();
        tx.send(hover()).expect("the hover queues");
        assert!(
            matches!(next_job(&rx, peek()), Job::Peek { .. }),
            "the drain took the click's peek out for a hover"
        );
        // The hover is picked up; the peek lands behind it — the peek
        // supersedes the transient hover.
        let (tx, rx) = mpsc::channel();
        tx.send(peek()).expect("the peek queues");
        assert!(
            matches!(next_job(&rx, hover()), Job::Peek { .. }),
            "the peek supersedes the hover it landed behind"
        );
    }

    impl ProjectSession {
        /// The main-repo splitter's root, for tests: the path the
        /// session was opened on.
        fn repo(&self) -> String {
            self.repo.to_string_lossy().into_owned()
        }
    }
}
