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
//!
//! A finished split stands in the [`crate::cache::splits`] — one file per repo
//! and target — under the hash of its diff: a review of unchanged
//! content is served the stored chunks whole — only the language
//! servers start — while content that moved re-splits and replaces its
//! entry. A regeneration never reads the cache: it asked for a fresh
//! grouping.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};

use futures::channel::mpsc as fmpsc;
use futures::channel::oneshot;
use rediff_core::{
    Definition, HoverDocs, LSPClient, SplitChunk, Splitter,
    config::{ContextMode, RediffConfig},
    git,
    github::{
        self, CheckRun, GithubUser, PendingWorkflowRun, PullRequest, PullRequestDiscussion,
        PullRequestReview, ReviewThread, WorkflowJobLog,
    },
    observer::{SplitEvent, SplitObserver},
};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{
    autodownload::Notice,
    cache,
    github_auth::{self, GithubAuth},
};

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
    /// The pull request `number`'s description: the request's own
    /// details — the description, its author, the opening time. The
    /// review header carries it once; best-effort like every GitHub
    /// read, the screen toasting the failure and standing with
    /// whatever it held before.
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
    /// Submit a review for pull request `number` on GitHub: the verdict
    /// event, the optional review body, and the inline comments — all
    /// published as one against the pull request's head commit.
    /// Replies with how it landed; the screen removes exactly the
    /// comments it carried from the store.
    SubmitPullRequestReview {
        repo: PathBuf,
        number: u64,
        event: github::ReviewEvent,
        body: Option<String>,
        comments: Vec<github::ReviewComment>,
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
    /// The review page went away: stop every language server. The
    /// splitters and the worktree stay — only the diff was being
    /// watched, and watching is what the servers were for.
    /// Fire-and-forget.
    StopLsp,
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
    /// What the drain weighs: a user-initiated job — the kind a waiting
    /// screen blocks on — never drops behind a watcher's poll, and a
    /// watcher's poll never drops one. Within one class the latest job
    /// wins, as before.
    const fn priority(&self) -> u8 {
        match self {
            // Stage-all, the base-branch fetch, and the GitHub
            // publishes are waiting screens' jobs like the others — the
            // screen blocks on their answer to act on it.
            Self::OpenProject { .. }
            | Self::Review { .. }
            | Self::Regenerate { .. }
            | Self::StageAll { .. }
            | Self::FetchPrBase { .. }
            | Self::SubmitPullRequestReview { .. } => 2,
            // A peek is user-initiated but cheap: it queues with the
            // watchers rather than jumping a split — the language
            // servers it queries are the split's, and asking mid-split
            // would only queue behind it anyway.
            Self::Reconfigure { .. }
            | Self::StopLsp
            | Self::Peek { .. }
            | Self::PeekFile { .. }
            // The pull-request list, the feedback reads, and the avatar
            // ask are user-facing but not urgent: a watcher poll never
            // drops them, and neither do they jump a review the
            // reviewer is waiting on. The thread's resolve, the
            // comment's reply, and the workflow run's approval ride
            // with them — each stands the screen's own busy stand, so
            // no pane blocks on their answer.
            | Self::FetchPullRequests { .. }
            | Self::FetchPullRequestDiscussion { .. }
            | Self::FetchPullRequestReviews { .. }
            | Self::FetchReviewThreads { .. }
            | Self::FetchChecks { .. }
            | Self::FetchCheckLogs { .. }
            | Self::ApproveWorkflowRun { .. }
            | Self::ResolveThread { .. }
            | Self::ReplyReviewComment { .. }
            | Self::DeleteReviewComment { .. }
            | Self::UpdateReviewComment { .. }
            | Self::FetchUserAvatar { .. } => 1,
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
            Self::ResolveThread { .. } => "resolve-thread",
            Self::ReplyReviewComment { .. } => "reply-review-comment",
            Self::DeleteReviewComment { .. } => "delete-review-comment",
            Self::UpdateReviewComment { .. } => "update-review-comment",
            Self::StageAll { .. } => "stage-all",
            Self::FetchPrBase { .. } => "fetch-pr-base",
            Self::SubmitPullRequestReview { .. } => "submit-pr-review",
            Self::FetchUserAvatar { .. } => "fetch-user-avatar",
            Self::RepoFingerprint { .. } => "repo-fingerprint",
            Self::Review { .. } => "review",
            Self::Regenerate { .. } => "regenerate",
            Self::StopLsp => "stop-lsp",
            Self::Peek { .. } => "peek",
            Self::PeekFile { .. } => "peek-file",
            Self::Hover { .. } => "hover",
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

/// The preview window's reach above and below a hit: two lines of
/// context on either side of the location's own line — five in all.
const PEEK_CONTEXT_RADIUS: usize = 2;

/// The lines around `line` (one-based, the sheet's unit) in the
/// checkout's copy of `path`, the hit's own line marked. An unreadable
/// file — deleted, binary, or beyond reading — leaves the picker's row
/// bare rather than failing the whole query.
async fn peek_context(path: &std::path::Path, line: usize) -> Option<PeekContext> {
    let bytes = tokio::fs::read(path).await.ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<&str> = text.lines().collect();
    if all.is_empty() {
        return None;
    }
    // The window: the hit's line with [`PEEK_CONTEXT_RADIUS`] above and
    // below — clamped to the file's edges, so a hit near the top or the
    // bottom still shows what the checkout holds around it.
    let last_line = all.len() - 1;
    let first = line.saturating_sub(PEEK_CONTEXT_RADIUS + 1).min(last_line);
    let last = (first + 2 * PEEK_CONTEXT_RADIUS + 1).min(all.len());
    Some(PeekContext {
        lines: all[first..last]
            .iter()
            .map(|line| (*line).to_owned())
            .collect(),
        index: line.saturating_sub(1).saturating_sub(first),
    })
}

/// Each location's preview: the checkout's lines around it, read from
/// the root the sheet would open the file at. Best-effort — a file the
/// root does not hold leaves its row bare rather than souring the query.
async fn attach_peek_context(root: &std::path::Path, locations: &mut [PeekLocation]) {
    for location in locations.iter_mut() {
        location.context = peek_context(&root.join(&location.path), location.line).await;
    }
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
    /// The pull request's description: `Ok` with the request's details
    /// — its description, author, and opening time — `Err` when the
    /// fetch itself failed. The review header carries it once.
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
    /// The stage-all job's answer: `Ok` when `git add -A` landed,
    /// `Err` with git's complaint — the screen toasts either.
    Staged(Result<(), String>),
    /// The GitHub publish's answer: `Ok` when the review landed, `Err`
    /// with the API's complaint. The screen removes the published
    /// comments from the store and toasts either way.
    Published(Result<(), String>),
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

/// A worker handle that accepts jobs but never answers them: the inbox
/// is kept open and unread, so every job stays queued with its reply
/// sender intact.
///
/// Tests that read the state an action stands up — the optimistic reply,
/// the withdrawn comment, the rewritten body — ride this handle. The real
/// worker's GitHub reads fail fast without a sign-in (as on CI, where no
/// token stands), and that fast answer would revert the stand before the
/// test reads it. An unanswered inbox holds the stand: the awaiting task
/// is resolved neither with an answer nor with a "lost job" (the sender
/// is never dropped), so it stands pending and the read sees the stand.
///
/// The receiver is leaked on purpose — dropping it, or any job it would
/// hold, closes the channel and drops the reply senders, resolving the
/// awaiting tasks and reverting the stands. The leak dies with the process.
#[cfg(test)]
pub fn spawn_silent() -> WorkerHandle {
    let (tx, rx) = mpsc::channel();
    std::mem::forget(rx);
    WorkerHandle { tx }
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
    WorkerHandle { tx }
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
/// the `!Send` split futures never leave it.
fn worker_runtime() -> Option<tokio::runtime::Runtime> {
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
        Job::FetchPullRequests { .. }
        | Job::FetchPullRequestDiscussion { .. }
        | Job::FetchPullRequestReviews { .. }
        | Job::FetchReviewThreads { .. }
        | Job::ResolveThread { .. }
        | Job::ReplyReviewComment { .. }
        | Job::DeleteReviewComment { .. }
        | Job::UpdateReviewComment { .. }
        | Job::FetchUserAvatar { .. } => {
            // GitHub's own business — the origin URL and the stored
            // sign-in carry it, the repo path alone.
            dispatch_github_job(runtime, session.as_ref(), job);
        }
        Job::FetchChecks { .. } | Job::FetchCheckLogs { .. } | Job::ApproveWorkflowRun { .. } => {
            // The checks' business — GitHub's own as well, stood out of
            // the dispatcher's arms: the head's checks and the runs
            // awaiting approval on it, the log sheet's workflow logs,
            // and the run's approval.
            dispatch_check_job(runtime, job);
        }
        Job::StageAll { .. }
        | Job::RepoFingerprint { .. }
        | Job::FetchPrBase { .. }
        | Job::SubmitPullRequestReview { .. } => {
            // The repository's own business — no session needed.
            dispatch_repo_job(runtime, job);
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
        Job::StopLsp => stop_lsp(runtime, session),
        Job::Peek { .. } | Job::PeekFile { .. } | Job::Hover { .. } => {
            run_peek_job(runtime, session, job);
        }
    }
}

/// The GitHub reads: the pull-request list, the request's conversation,
/// its reviews, the comment box's post, and the sign-in's face. Each
/// rides the origin URL and the stored sign-in — the repo path alone —
/// and answers its reply; the loop routes them here so the
/// session-bound arms stay the loop's whole business.
fn dispatch_github_job(
    runtime: &tokio::runtime::Runtime,
    session: Option<&ProjectSession>,
    job: Job,
) {
    match job {
        Job::FetchPullRequests { repo, reply } => {
            let outcome = runtime.block_on(fetch_pull_requests(
                session,
                &repo,
                github_auth::default_path().as_deref(),
            ));
            let _ = reply.send(Outcome::PullRequests(outcome));
        }
        Job::FetchPullRequestDiscussion {
            repo,
            number,
            reply,
        } => {
            let outcome = runtime.block_on(fetch_pull_request_discussion(
                &repo,
                number,
                github_auth::default_path().as_deref(),
            ));
            let _ = reply.send(Outcome::PullRequestDiscussion(outcome));
        }
        Job::FetchPullRequestReviews {
            repo,
            number,
            reply,
        } => {
            let outcome = runtime.block_on(fetch_pull_request_reviews(
                &repo,
                number,
                github_auth::default_path().as_deref(),
            ));
            let _ = reply.send(Outcome::PullRequestReviews(outcome));
        }
        Job::FetchReviewThreads {
            repo,
            number,
            reply,
        } => {
            let outcome = runtime.block_on(fetch_review_threads(
                &repo,
                number,
                github_auth::default_path().as_deref(),
            ));
            let _ = reply.send(Outcome::ReviewThreads(outcome));
        }
        Job::ResolveThread {
            thread_id,
            resolved,
            reply,
        } => {
            resolve_thread_job(runtime, &thread_id, resolved, reply);
        }
        Job::ReplyReviewComment {
            repo,
            number,
            database_id,
            body,
            reply,
        } => {
            reply_review_comment_job(runtime, &repo, number, database_id, &body, reply);
        }
        Job::DeleteReviewComment {
            repo,
            database_id,
            reply,
        } => {
            let outcome = runtime.block_on(delete_review_comment(
                &repo,
                database_id,
                github_auth::default_path().as_deref(),
            ));
            let _ = reply.send(Outcome::CommentDeleted(outcome));
        }
        Job::UpdateReviewComment {
            repo,
            database_id,
            body,
            reply,
        } => {
            let outcome = runtime.block_on(update_review_comment(
                &repo,
                database_id,
                &body,
                github_auth::default_path().as_deref(),
            ));
            let _ = reply.send(Outcome::CommentUpdated(outcome));
        }
        Job::FetchUserAvatar { reply } => {
            // The face is the sign-in's own business — the store's
            // default path, the API's answer, nothing of the repo's.
            let outcome =
                runtime.block_on(fetch_user_avatar(github_auth::default_path().as_deref()));
            let _ = reply.send(Outcome::UserAvatar(outcome));
        }
        _ => unreachable!("only the GitHub reads arrive"),
    }
}

/// The checks' business: the head's check runs and the log sheet's
/// workflow logs, the runs awaiting approval, and their approval —
/// GitHub's own business as well, stood out of the dispatcher's arms
/// like the repo and peek jobs stand out of the session-bound ones.
/// Each rides the origin URL and the stored sign-in — the repo path
/// alone — and answers its reply.
fn dispatch_check_job(runtime: &tokio::runtime::Runtime, job: Job) {
    match job {
        Job::FetchChecks {
            repo,
            number,
            reply,
        } => {
            fetch_checks_job(runtime, &repo, number, reply);
        }
        Job::FetchCheckLogs { repo, check, reply } => {
            fetch_check_logs_job(runtime, &repo, &check, reply);
        }
        Job::ApproveWorkflowRun {
            repo,
            run_id,
            reply,
        } => {
            approve_workflow_run_job(runtime, &repo, run_id, reply);
        }
        _ => unreachable!("only the checks' business arrives"),
    }
}

/// The Checks section's fetch's job body: stood out of the dispatch
/// like the others — the head SHA resolved once, then the head's
/// checks and the runs awaiting approval on it read beside it.
fn fetch_checks_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    number: u64,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(fetch_checks(
        repo,
        number,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::Checks(outcome));
}

/// The log sheet's fetch's job body: stood out of the dispatch like
/// the others — the job behind the clicked check and its log text.
fn fetch_check_logs_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    check: &CheckRun,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(fetch_check_logs(
        repo,
        check,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::CheckLogs(outcome));
}

/// The approval's job body: stood out of the dispatch like the others —
/// the run's approval posted, the run's ID riding back as the answer's
/// key.
fn approve_workflow_run_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    run_id: u64,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(approve_workflow_run(
        repo,
        run_id,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::WorkflowRunApproved(outcome.map(|()| run_id)));
}

/// The thread's resolve: the mutation keys on the thread's global node
/// ID — no repository-scoped URL: the client rides the stored sign-in
/// alone.
fn resolve_thread_job(
    runtime: &tokio::runtime::Runtime,
    thread_id: &str,
    resolved: bool,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(resolve_thread(
        github_auth::default_path().as_deref(),
        thread_id,
        resolved,
    ));
    let _ = reply.send(Outcome::ThreadResolved(outcome));
}

/// The comment's reply: the text rides to GitHub under the review
/// comment `comment_id` carries, on `repo`'s pull request `number`.
fn reply_review_comment_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    number: u64,
    comment_id: u64,
    body: &str,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(reply_review_comment(
        repo,
        number,
        comment_id,
        body,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::CommentReplied(outcome));
}

/// The session-free jobs: the repository's own business, live or not —
/// the git runs on the repo path alone and the GitHub publishes on the
/// origin URL and the stored sign-in. Each answers its reply; the loop
/// routes them here so the session-bound arms stay the loop's whole
/// business.
fn dispatch_repo_job(runtime: &tokio::runtime::Runtime, job: Job) {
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
        Job::SubmitPullRequestReview {
            repo,
            number,
            event,
            body,
            comments,
            reply,
        } => {
            // The publish is GitHub's own business — the origin URL
            // and the stored sign-in carry it, the repo path alone.
            let _ = reply.send(publish_outcome(
                runtime,
                &repo,
                number,
                Some((event, body)),
                &comments,
            ));
        }
        _ => unreachable!("only the session-free jobs arrive"),
    }
}

/// The peek family's jobs: the symbol queries and the file read. Each
/// asks the session — its servers or its checkout — and answers the
/// job's reply with what came back.
fn run_peek_job(runtime: &tokio::runtime::Runtime, session: &mut Option<ProjectSession>, job: Job) {
    match job {
        Job::Peek {
            target,
            file,
            line,
            character,
            reply,
        } => {
            let _ = reply.send(Outcome::Peek(runtime.block_on(peek(
                session.as_mut(),
                &target,
                &file,
                line,
                character,
            ))));
        }
        Job::PeekFile {
            target,
            path,
            reply,
        } => {
            let _ = reply.send(Outcome::PeekFile(runtime.block_on(peek_file(
                session.as_mut(),
                &target,
                &path,
            ))));
        }
        Job::Hover {
            target,
            file,
            line,
            character,
            reply,
        } => {
            let _ = reply.send(Outcome::Hover(runtime.block_on(hover(
                session.as_mut(),
                &target,
                &file,
                line,
                character,
            ))));
        }
        _ => unreachable!("only the peek family's jobs arrive"),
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

/// The open pull requests of `repo`'s GitHub origin: the repository
/// from the origin URL, the sign-in from the store at `auth_file` —
/// refreshed ahead of its expiry when the store carries the companion.
/// `Ok(None)` when the integration does not apply — an origin that is
/// no GitHub repository, or no stored sign-in to read the list with —
/// and the picker hides the section; `Err` when the fetch itself
/// failed or the sign-in died and a new one is owed.
async fn fetch_pull_requests(
    session: Option<&ProjectSession>,
    repo: &std::path::Path,
    auth_file: Option<&std::path::Path>,
) -> Result<Option<Vec<PullRequest>>, String> {
    if session.is_none() {
        return Err("no project is open".to_owned());
    }
    // The integration applies only with a GitHub origin and a stored
    // sign-in; without either the section stays hidden — silence, not
    // an error.
    let applies = git::remote_url(repo, git::GITHUB_REMOTE)
        .is_some_and(|url| github::parse_github_remote(&url).is_some())
        && github_auth::load_at(auth_file).is_some();
    if !applies {
        return Ok(None);
    }
    let (client, github_repo) = github_context(repo, auth_file).await?;
    tracing::debug!(
        "fetching the open pull requests of {}/{}",
        github_repo.owner,
        github_repo.name
    );
    let mut pulls = client
        .list_open_pull_requests(&github_repo)
        .await
        .map_err(|err| err.to_string())?;
    // The verdicts ride best-effort: the decisions' call failing
    // leaves the rows standing, their badges simply absent — the
    // list itself is the news, the verdicts its garnish. One GraphQL
    // call answers the whole list; the join keys by the request's
    // number.
    match client.fetch_review_decisions(&github_repo).await {
        Ok(decisions) => {
            for pr in &mut pulls {
                pr.review_decision = decisions
                    .iter()
                    .find(|(number, _)| *number == pr.number)
                    .map(|(_, decision)| *decision);
            }
        }
        Err(err) => {
            tracing::warn!("the review decisions could not be fetched: {err}");
        }
    }
    Ok(Some(pulls))
}

/// The conversation comments of `repo`'s pull request `number`: the
/// origin URL and the stored sign-in carry the call — the same context
/// every GitHub read rides — the repo path alone.
async fn fetch_pull_request_discussion(
    repo: &std::path::Path,
    number: u64,
    auth_file: Option<&std::path::Path>,
) -> Result<PullRequestDiscussion, String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .fetch_pull_request_discussion(&github_repo, number)
        .await
        .map_err(|err| err.to_string())
}

/// The submitted reviews of `repo`'s pull request `number`: the origin
/// URL and the stored sign-in carry the call — the same context every
/// GitHub read rides — the repo path alone.
async fn fetch_pull_request_reviews(
    repo: &std::path::Path,
    number: u64,
    auth_file: Option<&std::path::Path>,
) -> Result<Vec<PullRequestReview>, String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .fetch_pull_request_reviews(&github_repo, number)
        .await
        .map_err(|err| err.to_string())
}

/// The review threads of `repo`'s pull request `number`: GitHub's own
/// grouping of the request's feedback — resolved-able threads over
/// their comments — the origin URL and the stored sign-in carrying the
/// call, the repo path alone.
async fn fetch_review_threads(
    repo: &std::path::Path,
    number: u64,
    auth_file: Option<&std::path::Path>,
) -> Result<Vec<ReviewThread>, String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .fetch_review_threads(&github_repo, number)
        .await
        .map_err(|err| err.to_string())
}

/// The Checks section's fetch of `repo`'s pull request `number`: the
/// head SHA resolved once — the worker's own read of the request —
/// then the checks of that commit and the runs awaiting approval on
/// it read beside it, every page of them. Each read stands or fails
/// on its own: a fetch that fell before the reads began — no context,
/// no head — stands the same complaint in both. The origin URL and
/// the stored sign-in carry the calls — the same context every GitHub
/// read rides — the repo path alone.
async fn fetch_checks(
    repo: &std::path::Path,
    number: u64,
    auth_file: Option<&std::path::Path>,
) -> ChecksAnswer {
    // The common footing: the context and the head the reads anchor
    // at. A fall here stands the complaint in both reads' places.
    let resolved = async {
        let (client, github_repo) = github_context(repo, auth_file).await?;
        let sha = client
            .pull_request_head_sha(&github_repo, number)
            .await
            .map_err(|err| err.to_string())?;
        Ok::<_, String>((client, github_repo, sha))
    }
    .await;
    let (client, github_repo, sha) = match resolved {
        Ok(resolved) => resolved,
        Err(err) => {
            return ChecksAnswer {
                checks: Err(err.clone()),
                pending: Err(err),
            };
        }
    };
    // The two reads beside the one resolved head.
    ChecksAnswer {
        checks: client
            .fetch_check_runs(&github_repo, &sha)
            .await
            .map_err(|err| err.to_string()),
        pending: client
            .fetch_workflow_runs_awaiting_approval(&github_repo, &sha)
            .await
            .map_err(|err| err.to_string()),
    }
}

/// The log sheet's fetch: the log text of the job behind the clicked
/// check — its own GitHub page stands the job's ID whole, the suite
/// chain reads behind a page that stands none. The origin URL and the
/// stored sign-in carry the call — the same context every GitHub read
/// rides — the repo path alone.
async fn fetch_check_logs(
    repo: &std::path::Path,
    check: &CheckRun,
    auth_file: Option<&std::path::Path>,
) -> Result<WorkflowJobLog, String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .fetch_job_logs(&github_repo, check)
        .await
        .map_err(|err| err.to_string())
}

/// The run's approval: the fork and first-time-contributor gate
/// GitHub sets before a run from a public fork starts — the run's ID
/// keys the call, the sign-in stands behind the bearer token. GitHub's
/// refusal (a run that stands no approval, or a reviewer without the
/// repository's write access) answers as the error: nothing here fakes
/// the stand.
async fn approve_workflow_run(
    repo: &std::path::Path,
    run_id: u64,
    auth_file: Option<&std::path::Path>,
) -> Result<(), String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .approve_workflow_run(&github_repo, run_id)
        .await
        .map_err(|err| err.to_string())
}

/// The thread's resolved stand: the mutation keys on the thread's
/// global node ID, so no repository-scoped URL rides it — the client
/// builds from the stored sign-in alone. GitHub's refusal (a reviewer
/// without the repository's write access, most often) answers as the
/// error: nothing here fakes the stand.
async fn resolve_thread(
    auth_file: Option<&std::path::Path>,
    thread_id: &str,
    resolved: bool,
) -> Result<(), String> {
    let auth = current_auth(auth_file).await?;
    let client = github::GithubClient::try_new(auth.access_token).map_err(|err| err.to_string())?;
    client
        .set_review_thread_resolved(thread_id, resolved)
        .await
        .map_err(|err| err.to_string())
}

/// The reply's post: the text rides to GitHub as a reply under the
/// review comment `comment_id` carries — the same context every GitHub
/// read rides, the sign-in standing behind the bearer token. Answers
/// with the new comment's ID.
async fn reply_review_comment(
    repo: &std::path::Path,
    number: u64,
    comment_id: u64,
    body: &str,
    auth_file: Option<&std::path::Path>,
) -> Result<u64, String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .reply_to_review_comment(&github_repo, number, comment_id, body)
        .await
        .map_err(|err| err.to_string())
}

/// The comment's withdrawal: the reviewer's own review comment deleted
/// from `repo`'s pull request — the same context every GitHub read
/// rides, the sign-in standing behind the bearer token.
async fn delete_review_comment(
    repo: &std::path::Path,
    comment_id: u64,
    auth_file: Option<&std::path::Path>,
) -> Result<(), String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .delete_review_comment(&github_repo, comment_id)
        .await
        .map_err(|err| err.to_string())
}

/// The comment's edit: the reviewer's own review comment's body
/// rewritten on `repo`'s pull request — the same context every GitHub
/// read rides, the sign-in standing behind the bearer token.
async fn update_review_comment(
    repo: &std::path::Path,
    comment_id: u64,
    body: &str,
    auth_file: Option<&std::path::Path>,
) -> Result<(), String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .update_review_comment(&github_repo, comment_id, body)
        .await
        .map_err(|err| err.to_string())
}

/// The GitHub context every publish and fetch rides: the repository
/// parsed from `repo`'s origin URL and an authenticated client built
/// from the stored sign-in at `auth_file` — [`current_auth`] keeps its
/// token current. The origin that is no GitHub repository, or the
/// sign-in that died and cannot be renewed, says so in as many words.
async fn github_context(
    repo: &std::path::Path,
    auth_file: Option<&std::path::Path>,
) -> Result<(github::GithubClient, github::GithubRepo), String> {
    // Not a GitHub origin: the integration does not apply.
    let Some(url) = git::remote_url(repo, git::GITHUB_REMOTE) else {
        return Err(format!(
            "`{}` has no `{}` remote — only a GitHub repository can publish to GitHub",
            repo.display(),
            git::GITHUB_REMOTE
        ));
    };
    let Some(github_repo) = github::parse_github_remote(&url) else {
        return Err(format!(
            "the `{}` remote of `{}` is no GitHub repository — comments can only be published to GitHub",
            git::GITHUB_REMOTE,
            repo.display()
        ));
    };
    // No stored sign-in: there is nothing to publish with.
    let auth = current_auth(auth_file).await?;
    github::GithubClient::try_new(auth.access_token)
        .map(|client| (client, github_repo))
        .map_err(|err| err.to_string())
}

/// The stored sign-in at `auth_file` with its token current: loaded,
/// refreshed ahead of its expiry when the store carries the companion,
/// and the renewed pair stood back in the store — the next call reads
/// the fresh one. A sign-in that cannot be renewed is owed again: say
/// so rather than fail silently.
async fn current_auth(auth_file: Option<&std::path::Path>) -> Result<GithubAuth, String> {
    // No stored sign-in: there is nothing to work with.
    let Some(mut auth) = github_auth::load_at(auth_file) else {
        return Err("no GitHub sign-in is stored — sign in from Settings → GitHub".to_owned());
    };
    let now = github_auth::unix_now();
    if !auth.needs_refresh(now) {
        return Ok(auth);
    }
    let Some(refresh_token) = auth.refresh_token.as_ref().map(SecretString::expose_secret) else {
        return Err(
            "the GitHub sign-in has expired — sign in again from Settings → GitHub".to_owned(),
        );
    };
    match github::refresh_access_token(github::DEFAULT_CLIENT_ID, refresh_token).await {
        Ok(fresh) => {
            auth = GithubAuth {
                access_token: fresh.access_token,
                // The rotation replaces the companion: the old one is
                // dead once the new pair stands.
                refresh_token: fresh.refresh_token,
                expires_at: fresh
                    .expires_in
                    .map(|secs| now + i64::try_from(secs).unwrap_or(i64::MAX)),
                login: auth.login.take(),
                avatar_url: auth.avatar_url.take(),
            };
            github_auth::store_at(auth_file, &auth);
            Ok(auth)
        }
        Err(err) => Err(format!(
            "the GitHub sign-in could not be refreshed — sign in again from Settings → GitHub ({err})"
        )),
    }
}

/// The signed-in account's face, via the API: the stored sign-in's
/// token — [`current_auth`] keeps it current — asks the API for the
/// account, and the avatar it reports stands back in the store, so a
/// sign-in stored before the avatar field existed asks once and never
/// again. `Err` when no sign-in stands or the API refuses —
/// best-effort by contract: a comment without a face still stands.
async fn fetch_user_avatar(auth_file: Option<&std::path::Path>) -> Result<GithubUser, String> {
    let auth = current_auth(auth_file).await?;
    let user = github::fetch_user(&auth.access_token)
        .await
        .map_err(|err| err.to_string())?;
    if auth.avatar_url.is_none() && user.avatar_url.is_some() {
        let mut refreshed = auth;
        refreshed.login = Some(user.login.clone());
        refreshed.avatar_url.clone_from(&user.avatar_url);
        github_auth::store_at(auth_file, &refreshed);
    }
    Ok(user)
}

/// The review publish's body: run [`publish_to_github`] on the worker's
/// runtime and wrap its answer as the outcome the screen reads. The
/// sign-in stands at the store's default path — the same one every
/// GitHub call reads.
fn publish_outcome(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    number: u64,
    review: Option<(github::ReviewEvent, Option<String>)>,
    comments: &[github::ReviewComment],
) -> Outcome {
    Outcome::Published(runtime.block_on(publish_to_github(
        repo,
        github_auth::default_path().as_deref(),
        number,
        review,
        comments,
    )))
}

/// The review `repo`'s pull request `number` publishes to GitHub: the
/// head commit the publish is anchored at, the review submitted with
/// its inline comments when one stands, or every comment posted on its
/// own. Answers with how it landed — the screen removes the comments
/// it carried from the store.
async fn publish_to_github(
    repo: &std::path::Path,
    auth_file: Option<&std::path::Path>,
    number: u64,
    review: Option<(github::ReviewEvent, Option<String>)>,
    comments: &[github::ReviewComment],
) -> Result<(), String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    // The anchor: the pull request's head commit — the commit GitHub
    // weighs the review or the comment against.
    let commit_id = client
        .pull_request_head_sha(&github_repo, number)
        .await
        .map_err(|err| err.to_string())?;
    if let Some((event, body)) = review {
        client
            .submit_review(
                &github_repo,
                number,
                &commit_id,
                event,
                body.as_deref(),
                comments,
            )
            .await
            .map_err(|err| err.to_string())?;
        // A review's inline comments carry no captured IDs: GitHub
        // names them only on their own posts — and the publish removes
        // the landed comments from the store anyway, so there is no ID
        // to stand beside them.
        return Ok(());
    }
    // No review: every comment stands on its own — one post each, in
    // order, so a failure names the comment that refused. Each post's
    // answer carries the new comment's ID — nothing stands beside it
    // any more: the publish removes the landed comments from the store.
    for (ix, comment) in comments.iter().enumerate() {
        client
            .create_review_comment(&github_repo, number, &commit_id, comment)
            .await
            .map_err(|err| format!("comment {} of {}: {err}", ix + 1, comments.len()))?;
    }
    Ok(())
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
    /// Stopping the other splitter's language servers — only this
    /// review's splitter is watched, so the idle one's servers stand
    /// down before the split starts any of its own.
    StoppingServers,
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
fn review_refs(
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
            // carries it, the default branch otherwise. Resolved
            // before the head fetch — a base the checkout has not
            // fully fetched refuses the review before anything else
            // runs.
            let base_ref = pr_base_ref(repo, base)?;
            if !base.is_empty() {
                observer.emit(ReviewProgress::CheckingBase {
                    branch: base.clone(),
                });
            }
            ensure_base_fetched(repo, *number, base, &base_ref)?;
            // The head: GitHub's pull ref for the PR — the fork's
            // head commit included — fetched into rediff's own ref
            // and resolved to its commit.
            observer.emit(ReviewProgress::FetchingPullHead { number: *number });
            let head = git::fetch_pull_ref(repo, git::GITHUB_REMOTE, *number)
                .map_err(|err| format!("cannot fetch the head of pull request #{number}: {err}"))?;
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
/// Before splitting, the other splitter's servers are stopped and
/// the language servers this diff needs are ensured — a config
/// rewrite rebuilds both splitters on their existing repos.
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
    let (from_ref, to_ref, fingerprint, leftovers) = review_refs(&session.repo, target, &observer)?;

    // Only the splitter this review runs on is watched: stop the
    // other's servers before the split starts any of its own.
    observer.emit(ReviewProgress::StoppingServers);
    if target.uses_worktree() {
        session.main.lsp().shutdown().await;
    } else {
        session.branch.lsp().shutdown().await;
    }

    // The servers this review needs: installed where missing, and
    // the config rewritten to point at the managed copies. A rewrite
    // rebuilds both splitters — one config shape for the project —
    // which is also what drops the just-stopped servers' state.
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

/// The peek query a Ctrl/Cmd+click asks for: the symbol at
/// `file`:`line`:`character` (zero-based, the LSP unit) through the
/// target's language servers — definitions first, references when the
/// servers answer nothing about the spot. A click standing on the
/// definition itself answers with that spot and nothing new, so the
/// self-locations drop out (see [`peek_locations`]) and the references
/// fallback carries the click to the symbol's usages instead. A
/// definition outside the project — the standard library, a vendored
/// dependency — drops out the same way: the sheet only opens what the
/// checkout holds, and such an answer stops the query right there.
/// Searching every reference of a symbol defined outside the project is
/// a slow trip that fails as often as it lands, so the fallback does not
/// run over it. Every survivor rides a preview — the checkout's lines
/// around it (see [`attach_peek_context`]).
async fn peek(
    session: Option<&mut ProjectSession>,
    target: &ReviewTarget,
    file: &std::path::Path,
    line: u32,
    character: u32,
) -> Result<PeekOutcome, String> {
    let Some(session) = session else {
        return Err("no project is open".to_owned());
    };
    let started = std::time::Instant::now();
    // The checkout the sheets open files at — the same root
    // [`peek_file`] reads from, so a preview shows what the sheet will.
    let root = if target.uses_worktree() {
        session.worktree.clone()
    } else {
        session.repo.clone()
    };
    // The same splitter the review runs on: its servers are the ones
    // the diff's language was ensured on.
    let client = if target.uses_worktree() {
        session.branch.lsp()
    } else {
        session.main.lsp()
    };
    let position = rediff_core::Position { line, character };
    let definitions = client
        .go_to_definition(file, position, None)
        .await
        .map_err(|err| err.to_string())?;
    let (mut locations, outside_project) =
        peek_locations(client, definitions, file, line, character);
    // Nothing left to travel to and nothing pointing outside — the
    // servers knew nothing about the spot, or every answer was the
    // click's own. The references carry the click somewhere new: the
    // declaration itself stays out of them, and any self-locations drop
    // as above. An outside-project definition is the answer itself —
    // the symbol lives where the review cannot travel — so the search
    // stands down.
    let kind = if locations.is_empty() && !outside_project {
        let references = client
            .find_references(file, position, None)
            .await
            .map_err(|err| err.to_string())?;
        locations = peek_locations(client, references, file, line, character).0;
        PeekKind::References
    } else {
        PeekKind::Definition
    };
    attach_peek_context(&root, &mut locations).await;
    tracing::debug!(
        "peek {}:{}:{} → {kind:?} — {} location(s), outside_project={outside_project} in {:.1}s",
        file.display(),
        line,
        character,
        locations.len(),
        started.elapsed().as_secs_f64(),
    );
    Ok(PeekOutcome {
        kind,
        locations,
        outside_project,
    })
}

/// A server's answer as peek locations: repo-relative paths — the ones
/// outside the project dropped, the sheet could not open them anyway —
/// minus the locations standing on the click itself. Some servers answer
/// the declaration when the definition is asked of a name that is one;
/// that location says nothing new about where to travel, so it drops.
/// The flag says whether the answer held any location the checkout does
/// not hold: the sheet could not open those either, but their presence
/// tells the caller the symbol is defined somewhere the review cannot
/// travel to — an answer in its own right, not a silence to search
/// references over.
fn peek_locations(
    client: &LSPClient,
    definitions: Vec<Definition>,
    file: &std::path::Path,
    line: u32,
    character: u32,
) -> (Vec<PeekLocation>, bool) {
    let mut found = Vec::new();
    let mut outside = false;
    for definition in definitions {
        let Some(path) = client.relative_path(&definition.uri) else {
            // Outside the project — the standard library, a vendored
            // dependency. The sheet could not open it; the flag carries
            // the fact onward.
            outside = true;
            continue;
        };
        if path.as_path() == file && stands_on_the_click(&definition.range, line, character) {
            continue;
        }
        found.push(PeekLocation {
            path,
            line: definition.range.start.line as usize + 1,
            name: definition.name.clone(),
            range: Some((
                definition.range.start.line as usize,
                definition.range.start.character as usize,
                definition.range.end.line as usize,
                definition.range.end.character as usize,
            )),
            // The preview rides on afterwards — [`attach_peek_context`].
            context: None,
        });
    }
    (found, outside)
}

/// Whether `(line, character)` — zero-based, the LSP unit — stands
/// inside `range`: the location is the spot the click landed on, not a
/// destination away from it.
fn stands_on_the_click(range: &rediff_core::Range, line: u32, character: u32) -> bool {
    (line, character) >= (range.start.line, range.start.character)
        && (line, character) <= (range.end.line, range.end.character)
}

/// A peek sheet's file content: the whole file as the checkout the
/// target's splitter is rooted at holds it — the worktree for a branch
/// review, the project itself for a staged one.
async fn peek_file(
    session: Option<&mut ProjectSession>,
    target: &ReviewTarget,
    path: &std::path::Path,
) -> Result<PeekFileOutcome, String> {
    let Some(session) = session else {
        return Err("no project is open".to_owned());
    };
    let root = if target.uses_worktree() {
        &session.worktree
    } else {
        &session.repo
    };
    let resolved = root.join(path);
    let content = tokio::fs::read(&resolved)
        .await
        .map_err(|err| format!("cannot read {}: {err}", resolved.display()))?;
    Ok(PeekFileOutcome {
        path: path.to_path_buf(),
        content: String::from_utf8_lossy(&content).into_owned(),
    })
}

/// The hover answer a Ctrl/Cmd+hover asks for: the symbol at
/// `file`:`line`:`character` (zero-based, the LSP unit) through the
/// target's language servers. The same splitter the review runs on —
/// its servers are the ones the diff's language was ensured on. The
/// definition probe rides the same query — the worker runs one job at
/// a time, and two dispatched at once would squash each other — so
/// the flag the underline draws by lands with the docs.
async fn hover(
    session: Option<&mut ProjectSession>,
    target: &ReviewTarget,
    file: &std::path::Path,
    line: u32,
    character: u32,
) -> Result<HoverOutcome, String> {
    let Some(session) = session else {
        return Err("no project is open".to_owned());
    };
    let client = if target.uses_worktree() {
        session.branch.lsp()
    } else {
        session.main.lsp()
    };
    let started = std::time::Instant::now();
    let position = rediff_core::Position { line, character };
    let docs = client
        .hover(file, position, None)
        .await
        .map_err(|err| err.to_string())?;
    // The underline's signal: whether any server answers the spot with
    // a definition. A server that fails contributes nothing — the
    // client warns per server already — and a probe that cannot land
    // leaves the symbol un-underlined rather than souring the docs.
    let defined = match client.go_to_definition(file, position, None).await {
        Ok(definitions) => !definitions.is_empty(),
        Err(err) => {
            tracing::warn!(
                "cannot probe the definition at {}:{}:{}: {err}",
                file.display(),
                line,
                character
            );
            false
        }
    };
    tracing::debug!(
        "hover {}:{}:{} — defined={defined} in {:.1}s",
        file.display(),
        line,
        character,
        started.elapsed().as_secs_f64(),
    );
    Ok(HoverOutcome { docs, defined })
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

    fn open(dir: &std::path::Path) -> ProjectSession {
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
                ReviewProgress::StoppingServers,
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
                ReviewProgress::StoppingServers,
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
                ReviewProgress::StoppingServers,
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
    fn the_pull_request_list_needs_a_github_origin_and_a_sign_in() {
        // No session: the job has nothing to read a sign-in from.
        let dir = repo_with_branches();
        let auth_file = dir.path().join("github_token.json");
        let auth_file = Some(auth_file.as_path());
        assert_eq!(
            runtime().block_on(fetch_pull_requests(None, dir.path(), auth_file)),
            Err("no project is open".to_owned())
        );

        // No origin at all: the section stays hidden, silently.
        let session = open(dir.path());
        assert_eq!(
            runtime().block_on(fetch_pull_requests(Some(&session), dir.path(), auth_file)),
            Ok(None)
        );
        teardown_session(&runtime(), session);

        // An origin that is no GitHub repository: the same silence.
        run_git(
            dir.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://gitlab.com/owner/repo.git",
            ],
        );
        let session = open(dir.path());
        assert_eq!(
            runtime().block_on(fetch_pull_requests(Some(&session), dir.path(), auth_file)),
            Ok(None)
        );
        teardown_session(&runtime(), session);

        // A GitHub origin but no stored sign-in: the same silence —
        // the list needs one to read. (The origin URL is never dialled
        // here: the sign-in check comes first.)
        run_git(
            dir.path(),
            &[
                "remote",
                "set-url",
                "origin",
                "git@github.com:owner/repo.git",
            ],
        );
        let session = open(dir.path());
        assert_eq!(
            runtime().block_on(fetch_pull_requests(Some(&session), dir.path(), auth_file)),
            Ok(None)
        );
        teardown_session(&runtime(), session);
    }

    #[test]
    fn an_expired_sign_in_without_a_companion_says_so() {
        let dir = repo_with_branches();
        run_git(
            dir.path(),
            &["remote", "add", "origin", "git@github.com:owner/repo.git"],
        );
        let auth_file = dir.path().join("github_token.json");
        // A sign-in whose token died and carries no refresh companion:
        // nothing can renew it, and the fetch says so rather than
        // hiding the failure behind a silent empty list.
        github_auth::store_at(
            Some(auth_file.as_path()),
            &GithubAuth {
                access_token: SecretString::from("gho_dead"),
                refresh_token: None,
                expires_at: Some(github_auth::unix_now() - 10),
                login: None,
                avatar_url: None,
            },
        );
        let session = open(dir.path());
        let outcome = runtime().block_on(fetch_pull_requests(
            Some(&session),
            dir.path(),
            Some(auth_file.as_path()),
        ));
        match outcome {
            Err(message) => assert!(message.contains("sign in again"), "{message}"),
            Ok(other) => panic!("the expired sign-in must be an error, not {other:?}"),
        }
        teardown_session(&runtime(), session);
    }

    /// The avatar ask's preconditions: no stored sign-in says so in as
    /// many words, and a current sign-in comes back untouched — no
    /// refresh, no store write. Neither path dials GitHub: the API call
    /// itself is the network's, and the store's answers stand before it.
    #[test]
    fn the_avatar_ask_needs_a_sign_in_and_leaves_a_current_one_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let auth_file = dir.path().join("github_token.json");
        let auth_file = Some(auth_file.as_path());

        // No stored sign-in: the ask says so.
        let err = runtime()
            .block_on(fetch_user_avatar(auth_file))
            .expect_err("no sign-in stands");
        assert!(err.contains("no GitHub sign-in is stored"), "{err}");

        // A current sign-in — a non-expiring token: nothing to refresh,
        // the store stands as it is.
        github_auth::store_at(
            auth_file,
            &GithubAuth {
                access_token: SecretString::from("gho_current"),
                refresh_token: None,
                expires_at: None,
                login: Some("octocat".to_owned()),
                avatar_url: None,
            },
        );
        let auth = runtime()
            .block_on(current_auth(auth_file))
            .expect("the current sign-in comes back");
        assert_eq!(auth.login.as_deref(), Some("octocat"));
        assert_eq!(auth.avatar_url, None);
        // The store is untouched: no refresh stood, nothing was written.
        let stored = github_auth::load_at(auth_file).expect("the store reads");
        assert_eq!(stored.access_token.expose_secret(), "gho_current");
    }

    /// The publish's preconditions: a GitHub origin and a stored
    /// sign-in — every one missing says so in as many words rather
    /// than failing at the API. None of these paths dials GitHub.
    #[test]
    fn the_publish_needs_a_github_origin_and_a_sign_in() {
        let dir = repo_with_branches();
        let repo = dir.path();
        let auth_file = dir.path().join("github_token.json");
        let auth_file = Some(auth_file.as_path());

        // No origin at all.
        let err = runtime()
            .block_on(publish_to_github(repo, auth_file, 1, None, &[]))
            .expect_err("the missing origin fails the publish");
        assert!(err.contains("no `origin` remote"), "{err}");

        // An origin that is no GitHub repository.
        run_git(
            repo,
            &[
                "remote",
                "add",
                "origin",
                "https://gitlab.com/owner/repo.git",
            ],
        );
        let err = runtime()
            .block_on(publish_to_github(repo, auth_file, 1, None, &[]))
            .expect_err("the gitlab origin fails the publish");
        assert!(err.contains("no GitHub repository"), "{err}");

        // A GitHub origin but no stored sign-in: there is nothing to
        // publish with.
        run_git(
            repo,
            &[
                "remote",
                "set-url",
                "origin",
                "git@github.com:owner/repo.git",
            ],
        );
        let err = runtime()
            .block_on(publish_to_github(repo, auth_file, 1, None, &[]))
            .expect_err("the missing sign-in fails the publish");
        assert!(err.contains("no GitHub sign-in is stored"), "{err}");
    }

    /// A stored sign-in that has expired and carries no companion
    /// cannot be renewed — the publish says so rather than posting
    /// with a dead token.
    #[test]
    fn the_publish_of_an_expired_sign_in_without_a_companion_says_so() {
        let dir = repo_with_branches();
        let repo = dir.path();
        run_git(
            repo,
            &["remote", "add", "origin", "git@github.com:owner/repo.git"],
        );
        let auth_file = dir.path().join("github_token.json");
        github_auth::store_at(
            Some(auth_file.as_path()),
            &GithubAuth {
                access_token: SecretString::from("gho_dead"),
                refresh_token: None,
                expires_at: Some(github_auth::unix_now() - 10),
                login: None,
                avatar_url: None,
            },
        );
        let err = runtime()
            .block_on(publish_to_github(
                repo,
                Some(auth_file.as_path()),
                1,
                None,
                &[],
            ))
            .expect_err("the expired sign-in fails the publish");
        assert!(err.contains("sign in again"), "{err}");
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

    /// A peek's file read lands the checkout's content: a staged
    /// review reads the project itself.
    #[test]
    fn a_peek_file_reads_the_file_from_the_checkout() {
        let dir = repo_with_branches();
        std::fs::write(dir.path().join("note.txt"), "hello peek").expect("write");
        let mut session = open(dir.path());
        let outcome = runtime()
            .block_on(peek_file(
                Some(&mut session),
                &ReviewTarget::WorkingTree,
                std::path::Path::new("note.txt"),
            ))
            .expect("the file reads");
        assert_eq!(outcome.path, std::path::PathBuf::from("note.txt"));
        assert_eq!(outcome.content, "hello peek");
        teardown_session(&runtime(), session);
    }

    /// A branch review's peek reads the worktree — the checkout the
    /// branch's servers stand on — not the main repo.
    #[test]
    fn a_branch_peek_file_reads_the_worktree_checkout() {
        let dir = repo_with_branches();
        let mut session = open(dir.path());
        std::fs::write(session.worktree.join("wt.txt"), "worktree side").expect("write");
        let outcome = runtime()
            .block_on(peek_file(
                Some(&mut session),
                &ReviewTarget::Branch {
                    branch: "feature".to_owned(),
                },
                std::path::Path::new("wt.txt"),
            ))
            .expect("the file reads");
        assert_eq!(outcome.content, "worktree side");
        teardown_session(&runtime(), session);
    }

    /// A missing file fails the read with its path named — the sheet
    /// shows the message rather than an empty pane.
    #[test]
    fn a_peek_file_of_a_missing_file_fails_by_name() {
        let dir = repo_with_branches();
        let mut session = open(dir.path());
        let err = runtime()
            .block_on(peek_file(
                Some(&mut session),
                &ReviewTarget::WorkingTree,
                std::path::Path::new("gone.txt"),
            ))
            .expect_err("a missing file cannot read");
        assert!(err.contains("gone.txt"), "{err}");
        teardown_session(&runtime(), session);
    }

    /// Without configured language servers the query answers empty —
    /// no error: an unconfigured project simply has nothing to jump
    /// to, and the sheet's toast carries the emptiness.
    #[test]
    fn a_peek_without_matching_servers_answers_empty() {
        let dir = repo_with_branches();
        let mut session = open(dir.path());
        let outcome = runtime()
            .block_on(peek(
                Some(&mut session),
                &ReviewTarget::WorkingTree,
                std::path::Path::new("note.txt"),
                0,
                0,
            ))
            .expect("an unconfigured project answers");
        assert!(
            outcome.locations.is_empty(),
            "no language server answers the spot"
        );
        teardown_session(&runtime(), session);
    }

    /// The click's own spot drops out of the answer: a server asking
    /// for the definition of a name that is one answers with the
    /// declaration — a location saying nothing new about where to
    /// travel. Ranges away from the click ride, on any file.
    #[test]
    fn a_locations_own_spot_drops_out_of_the_answer() {
        use std::{path::Path, str::FromStr as _};

        use rediff_core::{Position, Range, Uri};

        let client = LSPClient::new(HashMap::new(), LspTimeouts::default(), Path::new("/proj"));
        let uri = Uri::from_str("file:///proj/src/main.rs").expect("the uri");
        let definition = |start: u32, end: u32| Definition {
            server: "fake".to_owned(),
            uri: uri.clone(),
            range: Range {
                start: Position {
                    line: 3,
                    character: start,
                },
                end: Position {
                    line: 3,
                    character: end,
                },
            },
            name: None,
            kind: None,
        };
        let file = Path::new("src/main.rs");

        // The click at (3, 5) stands inside 4..8 — the spot itself,
        // gone. The range's own ends hold the click: boundaries count.
        assert!(
            peek_locations(&client, vec![definition(4, 8)], file, 3, 5)
                .0
                .is_empty(),
            "the click's own spot drops"
        );
        assert!(
            peek_locations(&client, vec![definition(5, 8)], file, 3, 5)
                .0
                .is_empty(),
            "the range's start end holds the click"
        );
        assert!(
            peek_locations(&client, vec![definition(4, 5)], file, 3, 5)
                .0
                .is_empty(),
            "the range's end end holds the click"
        );

        // A range holding neither end of the click: a real destination,
        // with its one-based display line. Nothing points outside.
        let (elsewhere, outside) = peek_locations(&client, vec![definition(20, 24)], file, 3, 5);
        assert!(!outside, "the answer holds nothing outside the project");
        assert_eq!(elsewhere.len(), 1);
        assert_eq!(elsewhere[0].path, PathBuf::from("src/main.rs"));
        assert_eq!(elsewhere[0].line, 4);
        assert_eq!(elsewhere[0].range, Some((3, 20, 3, 24)));

        // Same numbers, a different file: never the click's own spot.
        let lib = Uri::from_str("file:///proj/src/lib.rs").expect("the uri");
        let other = Definition {
            uri: lib,
            ..definition(4, 8)
        };
        let (rides, outside) = peek_locations(&client, vec![other], file, 3, 5);
        assert!(!outside);
        assert_eq!(rides.len(), 1);
        assert_eq!(rides[0].path, PathBuf::from("src/lib.rs"));

        // Another line entirely: the click's own spot is line-specific.
        let (other_line, _) = peek_locations(&client, vec![definition(4, 8)], file, 4, 5);
        assert_eq!(other_line.len(), 1);
    }

    /// A server answering both the click's own spot and a real
    /// destination: the self-location drops, the destination rides —
    /// the picker carries the traveler onward.
    #[test]
    fn a_self_answer_beside_a_destination_keeps_the_destination() {
        use std::{path::Path, str::FromStr as _};

        use rediff_core::{Position, Range, Uri};

        let client = LSPClient::new(HashMap::new(), LspTimeouts::default(), Path::new("/proj"));
        let uri = Uri::from_str("file:///proj/src/main.rs").expect("the uri");
        let self_hit = Definition {
            server: "fake".to_owned(),
            uri: uri.clone(),
            range: Range {
                start: Position {
                    line: 3,
                    character: 4,
                },
                end: Position {
                    line: 3,
                    character: 8,
                },
            },
            name: None,
            kind: None,
        };
        let destination = Definition {
            server: "fake".to_owned(),
            uri,
            range: Range {
                start: Position {
                    line: 40,
                    character: 0,
                },
                end: Position {
                    line: 40,
                    character: 3,
                },
            },
            name: None,
            kind: None,
        };
        let file = Path::new("src/main.rs");
        let (locations, outside) = peek_locations(&client, vec![self_hit, destination], file, 3, 5);
        assert!(!outside, "both answers stand inside the project");
        assert_eq!(locations.len(), 1, "only the destination rides");
        assert_eq!(locations[0].line, 41);
    }

    /// A definition the checkout does not hold — the standard library's
    /// `UUID`, say: it drops from the locations, and the flag carries
    /// the fact onward. The query stops there: searching every reference
    /// of a symbol defined outside the project is the slow trip that
    /// fails, so the fallback does not run over such an answer.
    #[test]
    fn a_definition_outside_the_project_flags_instead_of_riding() {
        use std::{path::Path, str::FromStr as _};

        use rediff_core::{Position, Range, Uri};

        let client = LSPClient::new(HashMap::new(), LspTimeouts::default(), Path::new("/proj"));
        let stdlib = Uri::from_str("file:///usr/lib/python3.11/uuid.py").expect("the uri");
        let definition = Definition {
            server: "fake".to_owned(),
            uri: stdlib,
            range: Range {
                start: Position {
                    line: 299,
                    character: 0,
                },
                end: Position {
                    line: 299,
                    character: 4,
                },
            },
            name: None,
            kind: None,
        };
        let file = Path::new("app.py");
        let (locations, outside) = peek_locations(&client, vec![definition.clone()], file, 10, 4);
        assert!(outside, "the answer holds the project's edge");
        assert!(locations.is_empty(), "the sheet cannot open it");

        // Beside a destination inside the project: the destination
        // rides, the flag still stands — the picker carries the
        // traveler, and the outside answer colors nothing.
        let inside = Uri::from_str("file:///proj/app.py").expect("the uri");
        let destination = Definition {
            uri: inside,
            ..definition.clone()
        };
        let (locations, outside) =
            peek_locations(&client, vec![definition, destination], file, 10, 4);
        assert!(outside);
        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].path, PathBuf::from("app.py"));
    }

    /// The preview window: the hit's own line with two above and two
    /// below — clamped to the file's edges, so a hit near the top or
    /// the bottom still shows the lines the checkout holds around it.
    #[test]
    fn the_preview_window_holds_the_lines_around_a_hit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("a.rs");
        std::fs::write(&file, "one\ntwo\nthree\nfour\nfive\nsix\nseven\n").expect("write");

        // Mid-file: two above, the hit, two below — the hit marked.
        let mid = runtime()
            .block_on(peek_context(&file, 4))
            .expect("the window");
        assert_eq!(mid.lines, ["two", "three", "four", "five", "six"]);
        assert_eq!(mid.index, 2, "the hit's own line sits mid-window");

        // The first line: the window clamps to the top — nothing above,
        // the hit still marked at its head.
        let top = runtime()
            .block_on(peek_context(&file, 1))
            .expect("the window");
        assert_eq!(top.lines, ["one", "two", "three", "four", "five"]);
        assert_eq!(top.index, 0);

        // The last line: the window clamps to the bottom.
        let bottom = runtime()
            .block_on(peek_context(&file, 7))
            .expect("the window");
        assert_eq!(bottom.lines, ["five", "six", "seven"]);
        assert_eq!(bottom.index, 2);

        // A hit past the file's end: the tail shows, but the hit itself
        // stands in no line of it — nothing marks the window.
        let past = runtime()
            .block_on(peek_context(&file, 99))
            .expect("the window");
        assert_eq!(past.lines, ["seven"]);
        assert!(
            past.index >= past.lines.len(),
            "no line of the window stands on the hit"
        );
    }

    /// An unreadable file leaves the preview bare — the row stands
    /// without one rather than the query failing over it.
    #[test]
    fn an_unreadable_file_leaves_the_preview_bare() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            runtime()
                .block_on(peek_context(&dir.path().join("gone.rs"), 3))
                .is_none()
        );

        let empty = dir.path().join("empty.rs");
        std::fs::write(&empty, "").expect("write");
        assert!(runtime().block_on(peek_context(&empty, 1)).is_none());
    }

    /// Every location rides its own file's preview: the window reads
    /// from the root the sheet opens at — repo-relative path and all —
    /// and a file the root does not hold leaves its row bare.
    #[test]
    fn every_location_rides_its_own_files_preview() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("src")).expect("mkdir");
        std::fs::write(dir.path().join("src/a.rs"), "a1\na2\na3\na4\na5\na6\na7\n").expect("write");
        std::fs::write(dir.path().join("src/b.rs"), "b1\nb2\nb3\nb4\nb5\nb6\nb7\n").expect("write");
        let mut locations = vec![
            PeekLocation {
                path: PathBuf::from("src/a.rs"),
                line: 4,
                name: None,
                range: None,
                context: None,
            },
            PeekLocation {
                path: PathBuf::from("src/b.rs"),
                line: 2,
                name: None,
                range: None,
                context: None,
            },
            PeekLocation {
                path: PathBuf::from("src/gone.rs"),
                line: 3,
                name: None,
                range: None,
                context: None,
            },
        ];
        runtime().block_on(attach_peek_context(dir.path(), &mut locations));

        let a = locations[0].context.as_ref().expect("a's preview");
        assert_eq!(a.lines, ["a2", "a3", "a4", "a5", "a6"]);
        assert_eq!(a.index, 2);
        // A hit near the top: the window clamps, its line still marked.
        let b = locations[1].context.as_ref().expect("b's preview");
        assert_eq!(b.lines, ["b1", "b2", "b3", "b4", "b5"]);
        assert_eq!(b.index, 1);
        // The missing file: the row stands bare.
        assert!(locations[2].context.is_none());
    }

    /// A peek with no project open fails — the worker only peeks at
    /// what it holds.
    #[test]
    fn a_peek_without_a_project_fails() {
        let err = runtime()
            .block_on(peek(
                None,
                &ReviewTarget::WorkingTree,
                std::path::Path::new("a.rs"),
                0,
                0,
            ))
            .expect_err("no project");
        assert_eq!(err, "no project is open");
        let err = runtime()
            .block_on(peek_file(
                None,
                &ReviewTarget::WorkingTree,
                std::path::Path::new("a.rs"),
            ))
            .expect_err("no project");
        assert_eq!(err, "no project is open");
    }

    /// A hover with no project open fails — the worker only reads the
    /// checkout it holds.
    #[test]
    fn a_hover_without_a_project_fails() {
        let err = runtime()
            .block_on(hover(
                None,
                &ReviewTarget::WorkingTree,
                std::path::Path::new("a.rs"),
                0,
                0,
            ))
            .expect_err("no project");
        assert_eq!(err, "no project is open");
    }

    /// Without configured language servers a hover answers nothing —
    /// no error: an unconfigured project simply has no docs to read
    /// and no definition to know of, the hover card stays closed over
    /// the emptiness, and no symbol underlines.
    #[test]
    fn a_hover_without_matching_servers_answers_nothing() {
        let dir = repo_with_branches();
        let mut session = open(dir.path());
        let probe = runtime()
            .block_on(hover(
                Some(&mut session),
                &ReviewTarget::WorkingTree,
                std::path::Path::new("note.txt"),
                0,
                0,
            ))
            .expect("an unconfigured project answers");
        assert!(probe.docs.is_none(), "no language server answers the spot");
        assert!(
            !probe.defined,
            "no language server knows a definition either"
        );
        teardown_session(&runtime(), session);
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
