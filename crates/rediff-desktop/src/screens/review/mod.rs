//! The Review screen: one review session — the review target, its split
//! iteration, the selection, the unified left sidebar, and the retained
//! diff state. The screen owns the whole session: dispatch, outcome,
//! chunk switching, list rebuilding, the repo watcher that tells the
//! reviewer when the split went stale, and the re-split that answers it.
//! The Project screen creates it and pushes it; the page pops itself on
//! its back button and picks the diff mode up from the UI settings while
//! covered.
//!
//! The left sidebar is the session's one panel — collapsible sections
//! (reviews, patches, files, comments, view) over the copy control and
//! the re-generate footer, plus the review controls a pull-request
//! review carries alone. Every review — pull request included — stands
//! on the diff from its open: the pull request's description rides the
//! open's fetch but stands rendered nowhere on the page, and its
//! reviews ride it for the header's verdict badge and the sidebar's
//! list. The sidebar rides beside the diff in the flex row: it never
//! overlays the diff, and each section stays open until its own button
//! closes it. Comments belong to this review alone — the target's file
//! on disk — and carry the lines' content they were written against,
//! so a split that moves the content marks them outdated.
//!
//! The screen is big, so it is split by concern:
//!
//! - [`session`] — the worker dispatch, the progress drain, the repo
//!   watcher, regenerate/resplit, and the diff-mode policy;
//! - [`chunks`] — chunk and file selection, the Tests filter, the
//!   sidebar lists, reveal/copy/detail toggles;
//! - [`find`] — the diff viewer's find bar: the query over the installed
//!   diff's lines, its matches and their highlights;
//! - [`comments`] — the reviewer's comments: the store, its persistence,
//!   the outdated judgement, and the inline composer;
//! - [`discussion`] — the pull request's description: the fetch from
//!   GitHub, the header's item, and the watcher's refresh — beside the
//!   text helpers the page's Markdown bodies share;
//! - [`reviews`] — the pull request's submitted reviews: their fetch,
//!   the standing answers, and the verdict the header's badge reads;
//! - [`review_sheet`] — the review sheet: the left-side drawer a
//!   sidebar review row opens, carrying the review's message, its
//!   comments over their replies, the jump arrows, and the reply
//!   composer;
//! - [`threads`] — the pull request's review threads: the poll that
//!   keeps them current, the toasts their landings raise, and the
//!   replies and resolves the threads answer with;
//! - [`checks`] — the pull request head's check runs: the fetch and
//!   the poll that keep the sidebar's Checks section current, the
//!   display-state mapping the rows and badges ride, and the sorting
//!   and time formatters they read;
//! - [`check_sheet`] — the checks sheet: the right-side drawer a
//!   completed Actions row opens, carrying the workflow run's jobs
//!   and the completed ones' logs;
//! - [`github`] — publishing the review's comments to GitHub: the
//!   approve/reject review carrying every comment in the store as its
//!   inline comments;
//! - [`peek`] — the peek sheets: Ctrl/Cmd+click on a symbol resolves it
//!   through the language servers and slides the answer in from the
//!   right, sheet stacking as the reviewer travels deeper;
//! - [`hover`] — the hover docs card: Ctrl/Cmd+hover over a symbol asks
//!   the language servers for its docs, and the root raises a card
//!   beside the mouse with them;
//! - [`view`] — the elements: header, banner, sidebar, panes, diff
//!   annotations, and the sidebar's row builders.

mod check_sheet;
mod checks;
mod chunks;
mod comment_controls;
mod comments;
mod details;
mod discussion;
mod find;
mod github;
mod hover;
mod menu;
mod peek;
mod review_sheet;
mod reviews;
mod session;
mod threads;
mod view;

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, Focusable as _, IntoElement, Pixels, Render,
    Subscription, WeakEntity, Window,
    base::{NavMotion, NavStackState},
    component::{
        diff::{DiffFile, DiffMode, DiffSpanHighlight, DiffState},
        input::{InputEvent, InputState},
    },
};
use rediff_core::{SplitChunk, config::ContextMode};

use crate::{
    app::RediffApp,
    comments::Reviewer,
    settings::DiffModePref,
    worker::{self, CancelToken, ReviewTarget, WorkerHandle},
};

// The page's own actions: the composer's save key, the find bar's
// opening, the diff's change jumps, the running split's cancel, and the
// chunks' vim step. The save binding is registered with the page and
// handled on the composer itself — local to the comment; the others are
// bound at the app level and handled at the root, which knows which
// page is on top.
mod actions {
    #![allow(clippy::derive_partial_eq_without_eq)]
    gpui_kit::actions!(
        review,
        [
            SaveComment,
            FindInDiff,
            NextChange,
            PreviousChange,
            CancelSplit,
            VimDown,
            VimUp
        ]
    );
}
pub use actions::{
    CancelSplit, FindInDiff, NextChange, PreviousChange, SaveComment, VimDown, VimUp,
};

use comments::DraftComment;
use find::Find;
use view::render;

/// One collapsible section of the review screen's left sidebar: the
/// patches list, the current chunk's files, the review's comments, the
/// diff viewer's view settings, or — on a pull-request review — the
/// GitHub review controls. Each section has its own toggle — opening one
/// never closes another, and none of them overlays the diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SidebarSection {
    /// The head commit's check runs — every check GitHub carries on
    /// it, each row over its live status. Only a pull-request review
    /// carries it, and it stands above the reviews list. A completed
    /// Actions row opens its workflow run's log sheet; every other
    /// row opens its check's GitHub page.
    Checks,
    /// The pull request's submitted reviews — the compact list every
    /// row of which opens its review's sheet. Only a pull-request
    /// review carries it, and it stands above the chunk list.
    Reviews,
    Patches,
    Files,
    Comments,
    View,
    /// The pull-request review controls: the verdict buttons and the
    /// review comment. Only a pull-request review carries it.
    PullRequest,
}

/// One row of the sidebar's reviews list: a review the list renders,
/// oldest first, with the counters beside it. The row's click opens the
/// review's sheet — its message and every comment it carries.
pub(super) struct SidebarReviewRow {
    /// The review's ID — the row's key and the list's identity.
    pub id: u64,
    /// The author the row names — empty when GitHub carries none.
    pub author: String,
    /// The author's avatar image URL, when GitHub reports one.
    pub avatar_url: Option<String>,
    /// The verdict the row wears: approved, requested changes, or a
    /// comment without one.
    pub state: rediff_core::github::ReviewState,
    /// When the review was submitted — the API's `submitted_at`, ISO
    /// 8601; `None` while the review stands pending. The row's time
    /// reads it.
    pub submitted_at: Option<String>,
    /// The thread counters joined over the review: resolved and total,
    /// the tooltip reading "Resolved | Total comments from this
    /// review". Unthreaded comments ride the total alone.
    pub counters: rediff_core::github::ReviewCounters,
}

/// The Review screen's state. `loading` and `outdated` are independent
/// session flags; the sidebar's section toggles are independent UI
/// state — none of them bundles into a single mode.
#[expect(clippy::struct_excessive_bools)]
pub struct ReviewScreen {
    /// Toasts reach the root through it.
    weak: Option<WeakEntity<RediffApp>>,
    /// The navigation stack, shared with the root — the back button pops
    /// it directly.
    stack: Entity<NavStackState>,
    /// Set by the root right after construction; the sidebar rows'
    /// clicks come back through it.
    weak_self: Option<WeakEntity<Self>>,
    window_handle: AnyWindowHandle,
    worker: WorkerHandle,
    /// Stamps the dispatched job; a superseded result is ignored.
    generation: u64,
    /// The running dispatch's cancel token: the CANCEL button and ESC
    /// fire it, the worker aborts the split with it. `None` outside a
    /// dispatch.
    cancel: Option<CancelToken>,
    /// The diff mode last applied to the state: the persisted style
    /// preference resolved against the installed chunk's files, picked
    /// up again while the page is covered.
    diff_mode: DiffMode,

    /// The main repo root — the watcher fingerprints against it.
    repo_root: PathBuf,
    /// What this session reviews: the staged index or a branch.
    pub target: ReviewTarget,
    /// The loading state takes the page while a dispatch runs. Read from
    /// outside (the Project screen's duplicate-click guard).
    pub loading: bool,
    /// A failed dispatch's message: the center pane renders it with a
    /// retry instead of falling through to an empty state. Mutually
    /// exclusive with `loading` — a dispatch in flight clears it.
    failed: Option<String>,
    /// A review blocked on a base branch the checkout has not fully
    /// fetched: the message and the branch's name. The center pane
    /// stands with the fetch button instead of a dead end — the
    /// reviewer's decision, made in-app — and the review re-runs on
    /// what the fetch lands. Mutually exclusive with `loading` and
    /// `failed` — a dispatch in flight clears both. Crate-visible:
    /// the root's status-bar test blocks with it.
    pub(crate) blocked: Option<(String, String)>,
    /// The blocked pane's fetch is in flight: the button stands down
    /// until the answer lands — a second click would queue a
    /// duplicate fetch and a duplicate re-review.
    base_fetching: bool,
    /// A stage-all (`git add -A`) is in flight from the outdated
    /// banner: the button stands down until the answer lands, and a
    /// second click cannot queue a duplicate job — a superseded job's
    /// dropped reply would surface as a spurious complaint.
    staging: bool,
    /// The loading pane's fun line: picked when a dispatch starts,
    /// stood by the pane while it runs — the status bar carries the
    /// dispatch's phases; the bar is the source of truth of what runs,
    /// the pane stands on the mood.
    loading_mood: String,
    /// The split chunks, in review order — `None` until the first
    /// result lands.
    chunks: Option<Vec<SplitChunk>>,
    selected_chunk: usize,
    /// The chunk whose content is actually on screen — equals
    /// `selected_chunk` unless a switch failed to parse and was reverted.
    last_installed_chunk: usize,
    /// The repo-state fingerprint the split ran on: the branch tip SHA
    /// or the working tree digest the worker named with its result.
    /// `None` until the first result lands — or when the fingerprint
    /// could not be determined, which leaves the review unwatched.
    fingerprint: Option<String>,
    /// The working tree's leftover count the split baselined on — the
    /// watcher fires the leftovers' banner on the count moving away from
    /// it, while leftovers still stand. `None` for the other targets
    /// and when the read failed at split time; that dimension stays
    /// quiet until the next result.
    leftover_baseline: Option<usize>,
    /// Whether the index moved since the split ran — the banner's
    /// re-split escape rides on it: a re-split of an unchanged index
    /// re-splits the same diff, so the button stands only when the
    /// index actually moved. Stands with the banner.
    staged_moved: bool,
    /// The working tree's files outside the index when the banner
    /// raised: the count the stage-all escape reads and the note names.
    /// Stands with the banner.
    leftovers: usize,
    /// The repository moved under the session since the split ran —
    /// the index moved (the diff on screen is outdated), or files
    /// stand outside the index that the split never baselined. The
    /// banner stays until the reviewer re-splits, stages the leftovers
    /// and re-splits, or leaves the page.
    outdated: bool,
    /// The file whose whole contents currently replace the chunk diff,
    /// unfolded; `None` while the folded diff shows.
    revealed_file: Option<String>,
    /// The span a same-file go-to-definition jumped to and marked —
    /// the definition's own bytes on its line, until the next jump
    /// replaces it or a new chunk installs. See [`peek`].
    jump_highlight: Option<DiffSpanHighlight>,
    /// The file whose copy control is showing the "Copied" bubble: the
    /// control's click sets it, a timer clears it — a newer copy
    /// supersedes it.
    copied_file: Option<String>,
    diff_state: Entity<DiffState>,
    /// The review's comments: one per diff position, spanning every
    /// chunk of the split — and every change lands on disk in the
    /// review's comments file, so closing the app keeps them and
    /// reopening the same review reads them back. Comments belong to
    /// this review's target alone; they never cross reviews.
    comments: Vec<crate::comments::DiffComment>,
    /// The comments whose covered lines no longer read as they did when
    /// the comment was written — the [`comment_id`](crate::comments::comment_id)s
    /// of the outdated ones. Recomputed whenever the store or the split
    /// changes; the cards, the sidebar rows, and the copy control all
    /// read the verdict from here.
    comment_outdated: HashSet<String>,
    /// The comment a jump just landed on: its card flashes for a moment
    /// so the eye catches it among the diff's lines. Cleared by a timer
    /// (a newer jump supersedes it, the comparison keeping an older one
    /// from wiping the fresh flash) — the same shape as `copied_file`.
    comment_flash: Option<String>,
    /// The file the comments ride: derived from the repo and the target
    /// when the review starts, written on every change. `None` while the
    /// identity is unknown or the platform has no data directory —
    /// comments then live in memory alone.
    comment_path: Option<PathBuf>,
    /// The open inline composer: at most one position being commented;
    /// the view draws its box beneath that line.
    draft: Option<DraftComment>,
    /// The context mode the regenerate dialog stands at: set when the
    /// dialog opens — prefilled with the configured mode — and switched
    /// for one split alone; `None` while no dialog stands. The config
    /// file never carries the switch.
    regen_context_mode: Option<ContextMode>,
    /// The files sidebar's highlighted row: the file the reviewer last
    /// clicked. A new chunk's files have no row to stay on, so installing
    /// a chunk clears it.
    selected_file: Option<usize>,
    /// The whole sidebar folded away: the diff takes the window's whole
    /// width and the sidebar shrinks to a slim rail whose one button
    /// unfolds it again. Folding hides the sidebar without touching the
    /// sections' own open/closed state — unfolding brings them back
    /// exactly as they were. Stands open by default.
    pub sidebar_collapsed: bool,
    /// The sidebar's width once the reviewer has dragged its resize edge;
    /// `None` stands for the default `rems(20.)`. Resizing is a session
    /// matter — it rides the screen, not the stored settings.
    sidebar_width: Option<Pixels>,
    /// The press point and the width at the press, recorded when a resize
    /// drag begins: the drag's moves are measured as a delta from there,
    /// so the width tracks the pointer instead of jumping to it.
    resize_origin: Option<(Pixels, Pixels)>,
    /// The sidebar's sections, each open or closed on its own toggle.
    /// The patches list starts open — the review walks its patches
    /// first — and the rest start closed: the checks' header carries
    /// the head's CI standing as its per-state mini-badges, folded or
    /// not, so the section announces itself shut. The reviews, the
    /// files, the comments, and the view settings stay as the reviewer
    /// left them. The checks list stands above the reviews list, which
    /// stands above the chunk list — a pull-request review carries both
    /// alone.
    pub checks_open: bool,
    pub reviews_open: bool,
    pub patches_open: bool,
    pub files_open: bool,
    pub comments_open: bool,
    pub view_open: bool,
    /// The pull-request section's own toggle — the GitHub review
    /// controls at the sidebar's bottom. Only a pull-request review
    /// draws the section; the flag stands for it alone.
    pub pr_open: bool,
    /// The pull request's description — the request's own opening. The
    /// session's fetch stands it up when it lands, and the PR watcher's
    /// refresh stands a fresh one up too; `None` until one stands. The
    /// page renders no description of it — the fetch keeps the answer
    /// standing, the header's row is the whole of it.
    pr_timeline: Option<rediff_core::github::PullRequestDiscussion>,
    /// Whether a description fetch has landed since the session
    /// started — the watcher's refresh reads whether one ever did.
    discussion_fetched: bool,
    /// A description fetch is in flight: a second fetch does not queue
    /// behind it.
    discussion_fetching: bool,
    /// The pull request's submitted reviews — each over the verdict it
    /// carries and the inline comments it rides. The cache stands the
    /// last fetched answer up at the open, the session's fetch
    /// replaces it when it lands, and the PR watcher's refresh stands
    /// a fresh one up too; `None` until one stands. The header's
    /// verdict badge reads them on every tab.
    pr_reviews: Option<Vec<rediff_core::github::PullRequestReview>>,
    /// The pull request's review threads — GitHub's own grouping of
    /// the request's feedback into resolved-able threads. The cache
    /// stands the last fetched answer up at the open and the poll's
    /// fetch replaces it when it lands; the inline cards render them,
    /// the replies and resolves answer them. `None` until one stands.
    review_threads: Option<Vec<rediff_core::github::ReviewThread>>,
    /// A threads fetch is in flight: the poll does not queue behind it,
    /// and a slow API never stacks polls.
    threads_fetching: bool,
    /// The PR head's check runs: `None` until the first fetch lands,
    /// `Some` (possibly empty) after — the section reads the difference
    /// between "never fetched" and "no checks".
    checks: Option<Vec<rediff_core::github::CheckRun>>,
    /// The last fetch's complaint, standing inline until a fetch lands.
    checks_error: Option<String>,
    /// The checks' fetch — the head's check runs and the runs awaiting
    /// approval on it — is in flight: the poll does not queue behind
    /// it, and a slow API never stacks polls.
    checks_fetching: bool,
    /// The PR head's workflow runs awaiting approval — the fork and
    /// first-time-contributor gate. `None` until the first fetch lands,
    /// `Some` (possibly empty) after: a waiting run is a workflow run,
    /// not a check run, so the Checks section stands its rows above the
    /// check runs, each over its Approve button.
    pending_runs: Option<Vec<rediff_core::github::PendingWorkflowRun>>,
    /// The last pending-runs fetch's complaint, standing inline until a
    /// fetch lands — the section's own, never a toast.
    pending_runs_error: Option<String>,
    /// The run whose approval is in flight: its row's Approve button
    /// stands the spinner and ignores its click until the answer lands.
    approving_run: Option<u64>,
    /// The comment database IDs the previous threads' answer carried —
    /// the baseline the poll's diff weighs new comments against.
    /// `None` until the first fetch lands: the first answer stands its
    /// baseline silently — what moved before the poll stood up is news
    /// the poll never saw.
    comment_baseline: Option<HashSet<u64>>,
    /// The review IDs the previous reviews' answer carried — the
    /// baseline the poll's diff weighs new reviews against. `None`
    /// until the first landing stands it, silently.
    review_baseline: Option<HashSet<u64>>,
    /// The database IDs of the reviewer's own just-posted replies —
    /// the poll's toasts stay silent on them: the reviewer's own
    /// actions never toast.
    own_comment_ids: HashSet<u64>,
    /// The replies the reviewer posted that GitHub has not carried back
    /// yet: each stands optimistic in its thread — a card beneath the
    /// comment it answers — until the fetch brings the real one or the
    /// failure reverts it. See [`OptimisticReply`](threads::OptimisticReply).
    optimistic_replies: Vec<threads::OptimisticReply>,
    /// The last optimistic reply's sequence number — every new reply
    /// takes the next one, so a landing or a failure finds the reply it
    /// answers for and no neighbour's.
    next_reply_seq: u64,
    /// The thread comments whose resolved strips the reviewer expanded:
    /// a resolved thread stands collapsed by nature (a strip naming the
    /// comments it carries); the set carries the ones the reviewer
    /// opened, and the strip's click flips membership.
    expanded_threads: HashSet<String>,
    /// The threads the reviewer folded away to their line: the fold
    /// rides the reading of the diff — the comments stand folded while
    /// the code reads clean, and the line's click stands them back up.
    folded_threads: HashSet<String>,
    /// The `<details>` blocks the reviewer opened or closed by hand:
    /// the block's own stand — the `open` attribute's — is the default,
    /// and the header's click flips the entry. Keyed by the owner
    /// comment's id and the block's path within it (`0` at the top,
    /// `0/1` for a nested one), the same footing the thread stands ride.
    details_open: HashMap<String, bool>,
    /// The comments the reviewer's delete is in flight on: GitHub has
    /// not carried the removal back yet — a poll landing in the window
    /// stands the comments out until the answer lands either way. Keyed
    /// by the comment's database ID.
    pending_deletes: HashSet<u64>,
    /// The comments the reviewer's edit is in flight on: the old body
    /// and the new — a poll landing in the window stands the new body
    /// over, and the failure restores the old. Keyed by the comment's
    /// database ID.
    pending_edits: HashMap<u64, (String, String)>,
    /// The open edit composer — the thread comment being edited and
    /// its box, standing beneath the comment it answers. One at a
    /// time, the same footing the reply composer rides.
    edit_draft: Option<threads::ReplyDraft>,
    /// The review sheet's open edit composer — the sheet's own, standing
    /// beside the inline threads', never shared with it: the sheet's
    /// edits are written in the sheet.
    sheet_edit_draft: Option<threads::ReplyDraft>,
    /// The open reply composer — the thread comment being answered and
    /// its box. One reply at a time, the same footing the draft
    /// composer rides.
    reply_draft: Option<threads::ReplyDraft>,
    /// The review sheet's open reply composer — the sheet's own draft,
    /// standing beside the inline threads' composer, never shared with
    /// it: the sheet's replies are written in the sheet.
    sheet_reply_draft: Option<threads::ReplyDraft>,
    /// A publish just landed and its refetch is owed: a fetch failure
    /// right behind it carries the publish's own word — the
    /// just-published comments are on GitHub; they stand at the next
    /// successful refresh.
    just_published: bool,
    /// The feedback poll's failure streak has toasted its complaint —
    /// the rest of the streak stays quiet until one lands, the
    /// pull-request watcher's own rule.
    feedback_error_toasted: bool,
    /// Every review the sidebar's list renders, oldest first, with its
    /// resolved/total counter and the thread index it stands over: the
    /// row's click lands the reviewer on the review's first unresolved
    /// comment — or its first comment when all stand resolved. `None`
    /// until the first reviews' answer stands.
    sidebar_reviews: Option<Vec<SidebarReviewRow>>,
    /// Whether a reviews fetch has landed since the session started —
    /// the watcher's refresh reads whether one ever did.
    reviews_fetched: bool,
    /// A reviews fetch is in flight: a second fetch does not queue
    /// behind it.
    reviews_fetching: bool,
    /// Whether the review job has been dispatched even once. Every
    /// review dispatches at once through [`start`](Self::start) — a
    /// pull-request review's first open splits with the rest.
    pub(crate) split_started: bool,
    /// The reviewer behind the comments: the repository's git identity
    /// and the signed-in GitHub account's face, read once when the
    /// session starts. Every comment the screen writes is stamped with
    /// it.
    reviewer: Reviewer,
    /// The review comment the pull-request section collects — the body
    /// the approve/reject review carries. `None` outside a pull-request
    /// review, which has no section to collect one in — and until the
    /// deferred build lands it (see [`spawn_window_bound`](Self::spawn_window_bound)).
    review_body: Option<Entity<gpui_kit::component::input::TextareaState>>,
    /// A GitHub publish is in flight: the approve/reject buttons stand
    /// down until the answer lands — a second click would queue a
    /// duplicate publish.
    publishing: bool,
    /// The files whose detail card is open below their diff header. The
    /// header's info toggle drives it; the view builds each card's
    /// content from the parsed files at render time. Cleared when a new
    /// chunk installs — `set_files` resets expansion for the same
    /// reason.
    expanded_files: HashSet<String>,
    /// The topbar's search input, owned here so typing filters this
    /// screen's chunk list. `None` until the deferred build lands it
    /// (see [`spawn_window_bound`](Self::spawn_window_bound)) or the
    /// window is gone underneath. Read by the root during its render.
    pub(crate) search: Option<Entity<InputState>>,
    /// The standing chunk query, lowercased and trimmed.
    chunk_query: String,
    /// The search input's subscription; kept alive for the screen's
    /// lifetime — dropping it detaches the wiring. The deferred build
    /// stands it up with the input itself.
    search_sub: Option<Subscription>,
    /// The open find bar over the installed diff, if any — `None` while
    /// the bar is closed. See [`find`].
    find: Option<Find>,
    /// The peek sheets stacked on the window, top sheet last — the
    /// Ctrl/Cmd+click answers the reviewer travels through. See
    /// [`peek`].
    peek_sheets: Vec<Entity<peek::PeekSheetView>>,
    /// Stamps the peek dispatches; an answer lands only on the sheet
    /// whose request it carries, and only while that sheet stands on top.
    peek_generation: u64,
    /// Stamps the hover dispatches; an answer lands only while its stamp
    /// stands — a newer hover supersedes the query that raised it. See
    /// [`hover`].
    hover_generation: u64,
    /// The word the standing hover query asks for — file, one-based
    /// line, and the word itself — `None` while no query stands. The
    /// same word again neither re-dispatches nor re-stamps.
    hover_query: Option<(String, usize, String)>,
    /// The mouse's spot at the last hover dispatch, in the window's
    /// coordinates: the root's card lands beside it when the answer
    /// arrives.
    hover_anchor: gpui_kit::Point<gpui_kit::Pixels>,
    /// The span the standing hover query would underline — the word
    /// the pointer stands on, held back until the servers answer
    /// whether the symbol has a definition. See [`hover`].
    hover_pending_underline: Option<DiffSpanHighlight>,
    /// The underline the diff draws for the hovered symbol — the
    /// standing gesture's proof that the symbol is clickable. See
    /// [`hover`].
    hover_underline: Option<DiffSpanHighlight>,
    /// The peek sheet the standing hover gesture stands in — `None`
    /// while the gesture stands over the diff: the answer's underline
    /// routes to the home the query dispatched from. See [`hover`].
    hover_sheet: Option<Entity<peek::PeekSheetView>>,
}

impl ReviewScreen {
    // Nine positional handles is the shape every gpui screen
    // constructor grows to; a params struct would only rename them.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        weak: Option<WeakEntity<RediffApp>>,
        stack: Entity<NavStackState>,
        window_handle: AnyWindowHandle,
        worker: WorkerHandle,
        repo_root: PathBuf,
        target: ReviewTarget,
        diff_mode: DiffMode,
        reviewer: Reviewer,
        cx: &mut Context<Self>,
    ) -> Self {
        let diff_state = Self::birth_setup(cx, window_handle, &target, diff_mode);
        Self {
            weak,
            stack,
            weak_self: None,
            window_handle,
            worker,
            repo_root,
            generation: 0,
            cancel: None,
            diff_mode,
            target,
            loading: true,
            failed: None,
            blocked: None,
            base_fetching: false,
            staging: false,
            loading_mood: crate::app::fun_line(),
            chunks: None,
            selected_chunk: 0,
            last_installed_chunk: 0,
            fingerprint: None,
            leftover_baseline: None,
            staged_moved: false,
            leftovers: 0,
            outdated: false,
            revealed_file: None,
            jump_highlight: None,
            copied_file: None,
            diff_state,
            comments: Vec::new(),
            comment_outdated: HashSet::new(),
            comment_flash: None,
            comment_path: None,
            draft: None,
            regen_context_mode: None,
            selected_file: None,
            sidebar_collapsed: false,
            sidebar_width: None,
            resize_origin: None,
            // Checks stand folded from the first paint: the section's
            // header carries the head's CI standing as its per-state
            // mini-badges, folded or open — the rows open under the
            // reviewer's own click.
            checks_open: false,
            reviews_open: false,
            patches_open: true,
            files_open: false,
            comments_open: false,
            view_open: false,
            pr_open: false,
            pr_timeline: None,
            discussion_fetched: false,
            discussion_fetching: false,
            pr_reviews: None,
            reviews_fetched: false,
            reviews_fetching: false,
            review_threads: None,
            threads_fetching: false,
            checks: None,
            checks_error: None,
            checks_fetching: false,
            pending_runs: None,
            pending_runs_error: None,
            approving_run: None,
            comment_baseline: None,
            review_baseline: None,
            own_comment_ids: HashSet::new(),
            optimistic_replies: Vec::new(),
            next_reply_seq: 0,
            expanded_threads: HashSet::new(),
            folded_threads: HashSet::new(),
            details_open: HashMap::new(),
            pending_deletes: HashSet::new(),
            pending_edits: HashMap::new(),
            edit_draft: None,
            sheet_edit_draft: None,
            reply_draft: None,
            sheet_reply_draft: None,
            just_published: false,
            feedback_error_toasted: false,
            sidebar_reviews: None,
            split_started: false,
            reviewer,
            // The window-bound pieces: the deferred build stands them
            // up once the dispatch that raised this page has landed.
            review_body: None,
            publishing: false,
            expanded_files: HashSet::new(),
            search: None,
            chunk_query: String::new(),
            search_sub: None,
            find: None,
            peek_sheets: Vec::new(),
            peek_generation: 0,
            hover_generation: 0,
            hover_query: None,
            hover_anchor: gpui_kit::Point::new(gpui_kit::px(0.), gpui_kit::px(0.)),
            hover_pending_underline: None,
            hover_underline: None,
            hover_sheet: None,
        }
    }

    /// The constructor's one-time work: the session's diff state, the
    /// composer's save key, the watchers that ride the page from birth,
    /// and the window-bound pieces' deferred build. Returns the diff
    /// state.
    fn birth_setup(
        cx: &mut Context<Self>,
        window_handle: AnyWindowHandle,
        target: &ReviewTarget,
        diff_mode: DiffMode,
    ) -> Entity<DiffState> {
        // The diff state lives for the whole review session: one retained
        // entity, `set_files` on every chunk change.
        let diff_state = cx.new(|cx| DiffState::new(Vec::new(), cx).with_mode(diff_mode));
        // The composer's save key belongs to this page: the binding only
        // fires while the comment box holds the focus.
        cx.bind_keys([
            gpui_kit::KeyBinding::new("ctrl-enter", SaveComment, Some("CommentComposer")),
            gpui_kit::KeyBinding::new("cmd-enter", SaveComment, Some("CommentComposer")),
        ]);
        // The watcher rides the page from birth: it wakes, finds the page
        // not on top yet (the push comes right after), and starts asking
        // once the result gives it a baseline. The feedback poll rides
        // the page from birth the same way — the open's own fetch stands
        // the first answer up, and the poll keeps it current from its
        // first tick on.
        Self::spawn_repo_watch(cx);
        Self::spawn_feedback_watch(cx);
        // The window-bound pieces — the topbar's search input and the
        // pull-request section's review comment — are built once the
        // dispatch that raised this page has landed, not here: the
        // constructor runs inside a click or key dispatch, where the
        // window stands taken for the whole run and its handle refuses
        // the update. The task rides the page's executor — the window
        // standing free by the time it runs — and wakes the root with
        // the pieces. A window gone underneath leaves them absent.
        Self::spawn_window_bound(
            cx,
            window_handle,
            matches!(target, ReviewTarget::PullRequest { .. }),
        );
        diff_state
    }

    /// Whether this session reviews a pull request — the kind that
    /// carries the sidebar's reviews.
    pub(super) const fn is_pr_review(&self) -> bool {
        matches!(self.target, ReviewTarget::PullRequest { .. })
    }

    /// The window-bound pieces' deferred build: the topbar's search
    /// input and — on a pull-request review, the only review GitHub
    /// carries a review comment for — the section's review comment box.
    /// The constructor runs inside a dispatch, where the window stands
    /// taken for the whole run; this task rides the page's executor and
    /// runs once that dispatch has landed, the window standing free for
    /// its update. The root wakes with the pieces: the topbar reads the
    /// search off the page during its own render.
    fn spawn_window_bound(cx: &Context<Self>, window_handle: AnyWindowHandle, pull_request: bool) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let Some((search, review_body)) = window_handle
                .update(cx, |_view, window, cx| {
                    // The search filters the chunks — the page's one
                    // searchable list.
                    let search = cx.new(|cx| {
                        let mut input = InputState::new(window, cx);
                        input.set_placeholder("Search chunks…", window, cx);
                        input
                    });
                    let review_body = pull_request.then(|| {
                        cx.new(|cx| {
                            gpui_kit::component::input::TextareaState::new(window, cx)
                                .placeholder("Comment on the review…")
                        })
                    });
                    (search, review_body)
                })
                .ok()
            else {
                return;
            };
            let _ = this.update(cx, |screen, cx| {
                let search_sub = cx.subscribe(&search, |screen, input, ev: &InputEvent, cx| {
                    if matches!(ev, InputEvent::Change) {
                        screen.on_search_changed(&input, cx);
                    }
                });
                screen.search = Some(search);
                screen.search_sub = Some(search_sub);
                screen.review_body = review_body;
                cx.notify();
                // The topbar's search reads off this page during the
                // root's own render — wake it with the piece.
                if let Some(root) = screen.weak.clone() {
                    let _ = root.update(cx, |_, cx| cx.notify());
                }
            });
        })
        .detach();
    }

    /// The `/` keybinding: put the cursor in the topbar search. Takes
    /// the window the action listener already holds — a
    /// `window_handle.update` round trip would re-enter `update_window`
    /// while key dispatch holds it, and fail with "window not found".
    /// (`&mut Window` is required by `FocusHandle::focus` — clippy's
    /// needless-pass-by-ref-mut false-positives through the temporary
    /// chain.)
    #[allow(clippy::needless_pass_by_ref_mut)]
    pub fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(search) = self.search.clone() else {
            return;
        };
        search.read(cx).focus_handle(cx).focus(window, cx);
    }

    /// The screen's own weak handle, set right after construction — the
    /// sidebar rows need it before the first render.
    pub fn set_weak_self(&mut self, weak: WeakEntity<Self>) {
        self.weak_self = Some(weak);
    }

    /// The header's back button: pop to the picker. The diff is no
    /// longer being watched, so the language servers stop — the
    /// splitters and the worktree stay for the next review of this
    /// project. The page underneath refreshes: the tree may have
    /// moved outside the app while this page was covered.
    pub(super) fn go_back(&mut self, cx: &mut Context<Self>) {
        // The peek sheets are the review's — they go with the page.
        self.close_peek_sheets(cx);
        // So does the hover docs card standing over the diff.
        crate::app::clear_hover_card(self.weak.as_ref(), cx);
        // Fire-and-forget: the worker processes it in order, after any
        // split still in flight, and the servers restart lazily on
        // the next review.
        if !self.worker.send(worker::Job::StopLsp) {
            tracing::warn!("the review worker is gone — language servers stop at shutdown");
        }
        let stack = self.stack.clone();
        stack.update(cx, |stack, cx| {
            stack.pop(NavMotion::Immediate, cx);
            if let Some(project) = stack.current().cloned().and_then(|view| {
                view.downcast::<crate::screens::project::ProjectScreen>()
                    .ok()
            }) {
                project.update(cx, crate::screens::project::ProjectScreen::refresh_branches);
            }
        });
        cx.notify();
    }

    /// The CANCEL button or ESC over a running split: fire the
    /// dispatch's cancel token — the worker drops whatever the split
    /// waits on with the future — and take the trip home: the back
    /// button's own pop, the language servers' shutdown and all.
    pub fn cancel_split(&mut self, cx: &mut Context<Self>) {
        if !self.loading {
            return;
        }
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.go_back(cx);
    }
}

impl Render for ReviewScreen {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The diff style may have changed in Settings while this page was
        // covered; pick the current setting up before rendering. Dynamic
        // resolves against the files standing in the state right now.
        let pref = crate::entity::read_weak(self.weak.as_ref(), cx, |root| root.ui.diff_mode);
        if let Some(pref) = pref {
            let mode = resolve_diff_style(pref, self.diff_state.read(cx).files());
            if self.diff_mode != mode {
                self.apply_diff_mode(mode, cx);
            }
        }
        render(self, cx)
    }
}

/// The diff style as it lands: the persisted preference resolved against
/// the chunk's files. Dynamic reads them — a chunk whose every file
/// carries only additions or only deletions renders unified, the missing
/// side would otherwise be a column of empty cells; anything mixed keeps
/// the split. An empty chunk stands at split, the default.
fn resolve_diff_style(pref: DiffModePref, files: &[DiffFile]) -> DiffMode {
    match pref {
        DiffModePref::Unified => DiffMode::Unified,
        DiffModePref::Split => DiffMode::Split,
        DiffModePref::Dynamic => {
            let pure = |file: &DiffFile| file.additions() == 0 || file.deletions() == 0;
            if !files.is_empty() && files.iter().all(pure) {
                DiffMode::Unified
            } else {
                DiffMode::Split
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::diff::DiffSide;
    use rediff_core::github::{
        PendingWorkflowRun, PullRequestDiscussion, PullRequestReview, ReviewCommentSide,
        ReviewEvent, ReviewState, ReviewThread, ThreadComment,
    };

    use crate::{chunk_display, settings::TestsFilter};

    use super::*;

    /// Run the executor until `cond` holds: a worker's answer arrives
    /// from its own thread, and no single park is guaranteed to catch
    /// the wake-up it triggers.
    fn wait_for(
        cx: &mut gpui_kit::VisualTestContext,
        mut cond: impl FnMut(&mut gpui_kit::VisualTestContext) -> bool,
    ) {
        for _ in 0..200 {
            cx.cx.dispatcher.run_until_parked();
            if cond(cx) {
                return;
            }
        }
        cx.cx.dispatcher.run_until_parked();
    }

    const ADDED: &str = "diff --git a/new.txt b/new.txt\nnew file mode 100644\n\
--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,2 @@\n+one\n+two\n";
    const DELETED: &str = "diff --git a/gone.txt b/gone.txt\ndeleted file mode 100644\n\
--- a/gone.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-one\n-two\n";
    const MIXED: &str = "diff --git a/old.txt b/old.txt\n--- a/old.txt\n+++ b/old.txt\n\
@@ -1,2 +1,2 @@\n-gone\n+here\n keep\n";

    fn parsed(diff: &str) -> Vec<DiffFile> {
        DiffFile::parse(diff).expect("the fixture parses")
    }

    #[test]
    fn dynamic_style_reads_the_chunk_s_own_mix() {
        let added = parsed(ADDED);
        let deleted = parsed(DELETED);
        let mixed = parsed(MIXED);
        // The fixtures carry what their names say.
        assert_eq!(added[0].additions(), 2);
        assert_eq!(added[0].deletions(), 0);
        assert_eq!(deleted[0].deletions(), 2);
        assert_eq!(deleted[0].additions(), 0);
        assert!(mixed[0].additions() > 0 && mixed[0].deletions() > 0);

        // A chunk of nothing but pure files lands unified.
        assert_eq!(
            resolve_diff_style(DiffModePref::Dynamic, &added),
            DiffMode::Unified
        );
        assert_eq!(
            resolve_diff_style(DiffModePref::Dynamic, &deleted),
            DiffMode::Unified
        );
        assert_eq!(
            resolve_diff_style(
                DiffModePref::Dynamic,
                &[added[0].clone(), deleted[0].clone()]
            ),
            DiffMode::Unified
        );
        // One mixed file keeps the whole chunk split.
        assert_eq!(
            resolve_diff_style(DiffModePref::Dynamic, &[added[0].clone(), mixed[0].clone()]),
            DiffMode::Split
        );
        // An empty chunk stands at split, the default.
        assert_eq!(
            resolve_diff_style(DiffModePref::Dynamic, &[]),
            DiffMode::Split
        );
        // The explicit styles stand as they are, whatever the files carry.
        assert_eq!(
            resolve_diff_style(DiffModePref::Split, &added),
            DiffMode::Split
        );
        assert_eq!(
            resolve_diff_style(DiffModePref::Unified, &mixed),
            DiffMode::Unified
        );
    }

    // The comment feature's end-to-end tests. They drive the real
    // screen — `install_chunk`, `select_chunk`, the store, the render —
    // over the worker's real synthesis pipeline: the creation path, the
    // round trip between chunks, and the close-and-reopen the store
    // exists for.

    /// Park the executor and draw the window a few times: layout settles
    /// over frames, and an annotation's card only exists once its row
    /// has been measured and drawn.
    fn settle(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
    }

    /// A review screen on a window with `chunks` landed: every chunk's
    /// diff synthesized over `display` into its display files, the first
    /// chunk installed — what the review outcome produces, minus the
    /// dispatch. Everything downstream is real: `install_chunk`,
    /// `select_chunk`, the store, the render.
    fn review_over<'a>(
        cx: &'a mut gpui_kit::TestAppContext,
        mode: DiffMode,
        display: &str,
        chunks: &[String],
    ) -> (Entity<ReviewScreen>, &'a mut gpui_kit::VisualTestContext) {
        review_over_target(cx, mode, ReviewTarget::WorkingTree, display, chunks)
    }

    /// [`review_over`] over a given target — the pull-request reviews
    /// stand the same way, the target's only difference.
    fn review_over_target<'a>(
        cx: &'a mut gpui_kit::TestAppContext,
        mode: DiffMode,
        target: ReviewTarget,
        display: &str,
        chunks: &[String],
    ) -> (Entity<ReviewScreen>, &'a mut gpui_kit::VisualTestContext) {
        let worker = worker::spawn();
        let stack = cx.new(|_| NavStackState::new());
        let (screen, cx) = cx.add_window_view({
            move |window, cx| {
                ReviewScreen::new(
                    None,
                    stack.clone(),
                    window.window_handle(),
                    worker.clone(),
                    PathBuf::from("."),
                    target,
                    mode,
                    Reviewer::default(),
                    cx,
                )
            }
        });
        // The screen's own weak handle, set right after construction like
        // the picker does — every UI handler reaches the screen through it.
        let weak_self = screen.downgrade();
        screen.update(cx, |screen, _| screen.set_weak_self(weak_self));
        screen.update(cx, |screen, cx| {
            screen.loading = false;
            screen.chunks = Some(
                chunks
                    .iter()
                    .enumerate()
                    .map(|(ix, diff)| SplitChunk {
                        title: format!("chunk {ix}"),
                        diff: diff.clone(),
                        diff_without_tests: String::new(),
                        diff_only_tests: String::new(),
                        hunk_ids: vec![0],
                        test_hunks: Vec::new(),
                    })
                    .collect(),
            );
            let _ = display;
            screen.install_chunk(cx);
        });
        settle(cx);
        (screen, cx)
    }

    /// The page underneath a review on the test stack: the pop's
    /// landing spot, as the project screen stands under a real review.
    struct UnderPage;

    impl Render for UnderPage {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            gpui_kit::div()
        }
    }

    /// A root view whose press builds a review the way the picker's row
    /// does — inside the click dispatch, the window held for its run.
    /// The build's answer rides the shared holder out to the test.
    struct ClickToReview {
        holder: std::rc::Rc<std::cell::RefCell<Option<Entity<ReviewScreen>>>>,
    }

    impl Render for ClickToReview {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            use gpui_kit::{InteractiveElement as _, StatefulInteractiveElement as _};
            let holder = self.holder.clone();
            // The id lifts the div to a `Stateful` — the shape that
            // carries the click listener, as the sidebar rows' do.
            gpui_kit::div()
                .id("click-to-review")
                .debug_selector(|| "click-to-review".to_owned())
                .on_click(move |_, window, cx| {
                    let handle = window.window_handle();
                    let worker = worker::spawn();
                    let stack = cx.new(|_| NavStackState::new());
                    let review = cx.new(|cx| {
                        ReviewScreen::new(
                            None,
                            stack,
                            handle,
                            worker,
                            PathBuf::from("."),
                            pr_target(),
                            DiffMode::Unified,
                            Reviewer::default(),
                            cx,
                        )
                    });
                    *holder.borrow_mut() = Some(review);
                })
        }
    }

    /// A review screen with a dispatch in flight: the spinner takes the
    /// page and the screen carries the cancel token a live dispatch
    /// would — the state `start` leaves the screen in until the worker
    /// answers. The page underneath is the pop's landing spot.
    fn loading_over(
        cx: &mut gpui_kit::TestAppContext,
    ) -> (
        Entity<ReviewScreen>,
        &mut gpui_kit::VisualTestContext,
        CancelToken,
    ) {
        let worker = worker::spawn();
        let stack = cx.new(|_| NavStackState::new());
        let under = cx.new(|_| UnderPage);
        stack.update(cx, |stack, cx| {
            stack.push(under, NavMotion::Immediate, cx);
        });
        let view_stack = stack.clone();
        let (screen, cx) = cx.add_window_view({
            move |window, cx| {
                ReviewScreen::new(
                    None,
                    view_stack,
                    window.window_handle(),
                    worker,
                    PathBuf::from("."),
                    ReviewTarget::WorkingTree,
                    DiffMode::Unified,
                    Reviewer::default(),
                    cx,
                )
            }
        });
        let weak_self = screen.downgrade();
        screen.update(cx, |screen, _| screen.set_weak_self(weak_self));
        // The review rides the stack like the real push does: the
        // pop's trip home is what the cancel test measures.
        stack.update(cx, |stack, cx| {
            stack.push(screen.clone(), NavMotion::Immediate, cx);
        });
        let cancel = CancelToken::new();
        screen.update(cx, |screen, _| {
            screen.loading = true;
            screen.cancel = Some(cancel.clone());
        });
        (screen, cx, cancel)
    }

    /// The baseline: one file, a replacement hunk per chunk, unified.
    /// The comment renders in its own chunk, folds away in the other
    /// one — and stands again once the reviewer comes back.
    #[gpui_kit::test]
    fn a_saved_comment_survives_a_chunk_round_trip(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
        });
        settle(cx);
        assert!(
            cx.debug_bounds("comment-card").is_some(),
            "the saved comment renders under its line in its own chunk"
        );
        // Away to the other chunk: the comment's line folds there with
        // everything outside this chunk's hunks — the card must be gone.
        screen.update(cx, |screen, cx| screen.select_chunk(1, cx));
        settle(cx);
        let installed = cx.update(|_window, cx| screen.read(cx).last_installed_chunk);
        assert_eq!(installed, 1, "the trip to chunk B installed");
        assert!(
            cx.debug_bounds("comment-card").is_none(),
            "the comment folds away in the chunk that does not show its line"
        );
        // And back — the comment stands again under its line.
        screen.update(cx, |screen, cx| screen.select_chunk(0, cx));
        settle(cx);
        let installed = cx.update(|_window, cx| screen.read(cx).last_installed_chunk);
        assert_eq!(installed, 0, "the trip back installed chunk A");
        assert!(
            cx.debug_bounds("comment-card").is_some(),
            "the comment survives the round trip between chunks"
        );
    }

    /// The creation path end to end: the composer opens over the line,
    /// the reviewer types with real key events, Ctrl+Enter saves — the
    /// text must reach the store through the binding, the composer must
    /// close, and the card must render in its place.
    #[gpui_kit::test]
    fn typed_text_reaches_the_store_through_the_composer(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        // The reviewer points at the changed line: the composer opens
        // where the add button would have opened it.
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| {
                screen.start_comment("f.txt".to_owned(), DiffSide::Modified, 10, 10, window, cx);
            });
        });
        settle(cx);
        assert!(
            cx.debug_bounds("comment-composer").is_some(),
            "the composer renders beneath the line"
        );
        // Real typing: the keystrokes must land in the box.
        cx.simulate_input("check this");
        let typed = cx.update(|_window, cx| {
            screen
                .read(cx)
                .draft
                .as_ref()
                .map(|draft| draft.input.read(cx).value().to_string())
        });
        assert_eq!(
            typed.as_deref(),
            Some("check this"),
            "the keystrokes reach the box"
        );
        // Ctrl+Enter saves — the page's binding, the composer's handler,
        // the store.
        cx.simulate_keystrokes("ctrl-enter");
        settle(cx);
        let stored = cx.update(|_window, cx| screen.read(cx).comments.clone());
        assert_eq!(stored.len(), 1, "Ctrl+Enter saved the comment");
        assert_eq!(
            stored[0].text, "check this",
            "the saved text is the typed text"
        );
        assert_eq!(stored[0].start, 10);
        assert_eq!(stored[0].end, 10);
        let draft_gone = cx.update(|_window, cx| screen.read(cx).draft.is_none());
        assert!(draft_gone, "the composer closed after the save");
        assert!(
            cx.debug_bounds("comment-card").is_some(),
            "the card renders in place of the composer"
        );
    }

    /// The topbar query filters the chunk list by title: row 0 of the
    /// filtered set is the first matching chunk, not stack index 0.
    #[gpui_kit::test]
    fn the_topbar_query_filters_the_chunk_list(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        screen.update(cx, |screen, cx| {
            screen.chunk_query = "chunk 1".to_owned();
            assert_eq!(screen.searchable_chunk_indices(cx), vec![1]);
            // Row 0 under the query is chunk 1.
            screen.select_chunk(0, cx);
        });
        settle(cx);
        let installed = cx.update(|_window, cx| screen.read(cx).last_installed_chunk);
        assert_eq!(installed, 1, "the query's row 0 installed chunk 1");
    }

    /// The reviewer's exact complaint as a test: write a comment, close
    /// the app, reopen the same review — the comment must be back. The
    /// comments file is injected so the test never touches the
    /// machine's real data directory; the file's derivation is tested
    /// in `comments`.
    #[gpui_kit::test]
    fn a_comment_survives_closing_and_reopening_the_review(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("comments.json");
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");

        // The first session: the comment is saved — and it lands on disk.
        let (screen, cx) = review_over(
            cx,
            DiffMode::Unified,
            &display,
            &[first.clone(), second.clone()],
        );
        screen.update(cx, |screen, _| screen.comment_path = Some(file.clone()));
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
        });
        let written = cx.update(|_window, _cx| {
            std::fs::read_to_string(&file).expect("the save wrote the file")
        });
        assert!(
            written.contains("check this"),
            "the comment is on disk: {written}"
        );

        // The second session: a fresh screen over the same file reads
        // the store back.
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        screen.update(cx, |screen, _| screen.comment_path = Some(file));
        screen.update(cx, |screen, _| screen.read_stored_comments());
        let loaded = cx.update(|_window, cx| screen.read(cx).comments.clone());
        assert_eq!(loaded.len(), 1, "the reopened review carries the comment");
        assert_eq!(loaded[0].path, "f.txt");
        assert_eq!(loaded[0].side, DiffSide::Modified);
        assert_eq!(loaded[0].start, 10);
        assert_eq!(loaded[0].end, 10);
        assert_eq!(loaded[0].text, "check this");
        // The line content it was written against rides back too — the
        // reopened review judges it against the same baseline.
        assert_eq!(loaded[0].line_content, "TEN");
    }

    /// A chunk diff for `file` with one replacement at line 2.
    fn file_chunk(file: &str, marker: &str) -> String {
        format!(
            "diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n\
             @@ -1,3 +1,3 @@\n line 1\n-old\n+{marker}\n line 3\n"
        )
    }

    /// A chunk diff that renders `file` whole — all `total` lines as
    /// context except `changed`, which this chunk alone replaces with
    /// `marker`. The real split runs with enormous context, so every
    /// chunk carries the whole file and a file scattered over several
    /// patches renders whole in each: the patch that owns a line's
    /// change marks it, the others carry it as context.
    fn whole_file_chunk(file: &str, changed: usize, marker: &str, total: usize) -> String {
        let mut patch = format!(
            "diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n@@ -1,{total} +1,{total} @@\n"
        );
        for n in 1..=total {
            let line = if n == changed {
                format!("-line {n}\n+{marker}\n")
            } else {
                format!(" line {n}\n")
            };
            patch.push_str(&line);
        }
        patch
    }

    /// The patches sidebar's highlighted row — the row lit because the
    /// chunk under review stands there. Derived from the selection, so
    /// it is exactly where a jump or an arrow step landed.
    fn chunks_highlight(
        screen: &Entity<ReviewScreen>,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> Option<usize> {
        cx.update(|_window, cx| screen.read(cx).highlighted_chunk_row(cx))
    }

    /// A comment jump travels to the comment's patch and the patches
    /// highlight follows: the comment sits on the second patch's file,
    /// the reviewer stands on the first — the jump selects the second
    /// and lights its row.
    #[gpui_kit::test]
    fn a_comment_jump_moves_the_patches_highlight(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let chunks = [file_chunk("a.txt", "NEW_A"), file_chunk("b.txt", "NEW_B")];
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &chunks);
        settle(cx);
        assert_eq!(cx.update(|_window, cx| screen.read(cx).selected_chunk), 0);
        assert_eq!(chunks_highlight(&screen, cx), Some(0));

        // A comment on the second patch's file, jumped to from the first.
        screen.update(cx, |screen, cx| {
            screen.save_comment("b.txt".to_owned(), DiffSide::Modified, 2, 2, "look", cx);
            screen.jump_to_comment("b.txt", DiffSide::Modified, 2, 2, cx);
        });
        settle(cx);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).selected_chunk),
            1,
            "the jump selected the comment's patch"
        );
        assert_eq!(
            chunks_highlight(&screen, cx),
            Some(1),
            "the patches highlight followed the jump"
        );
    }

    /// A jump lands on the comment and flashes its card: the screen holds
    /// the landed comment's id while the flash stands, so the card washes
    /// for a moment and the eye catches it among the diff's lines.
    #[gpui_kit::test]
    fn a_comment_jump_flashes_the_landed_card(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let chunks = [file_chunk("a.txt", "NEW_A"), file_chunk("b.txt", "NEW_B")];
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &chunks);
        settle(cx);
        // A comment on the second patch's line; nothing flashes yet.
        screen.update(cx, |screen, cx| {
            screen.save_comment("b.txt".to_owned(), DiffSide::Modified, 2, 2, "look", cx);
        });
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).comment_flash.clone()),
            None,
            "no card flashes before the jump"
        );
        // The jump lands on it: the card's id stands as the flash.
        screen.update(cx, |screen, cx| {
            screen.jump_to_comment("b.txt", DiffSide::Modified, 2, 2, cx);
        });
        settle(cx);
        let expected = crate::comments::comment_id("b.txt", DiffSide::Modified, 2, 2);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).comment_flash.clone()),
            Some(expected),
            "the jumped-to comment's card is the one that flashes"
        );
        // The flash stands while the card renders: the jump installed the
        // comment's patch, and the flashed card draws under its line.
        assert!(
            cx.debug_bounds("comment-card").is_some(),
            "the flashed card renders in the installed chunk"
        );
    }

    /// The flash never shifts the diff's lines: the card's border stands
    /// reserved — transparent at rest, lit on the jump — so lighting it
    /// changes the card's colour and nothing else. The card measures the
    /// same box before the jump and while it flashes.
    #[gpui_kit::test]
    fn the_flash_border_never_shifts_the_lines(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        settle(cx);
        // A comment on the installed chunk's own line: the card renders
        // at rest, and the jump stays on this chunk — scroll and flash
        // only, no re-install.
        screen.update(cx, |screen, cx| {
            screen.save_comment("f.txt".to_owned(), DiffSide::Modified, 10, 10, "look", cx);
        });
        settle(cx);
        let before = cx
            .debug_bounds("comment-card")
            .expect("the card renders at rest");
        screen.update(cx, |screen, cx| {
            screen.jump_to_comment("f.txt", DiffSide::Modified, 10, 10, cx);
        });
        settle(cx);
        assert!(
            cx.update(|_window, cx| screen.read(cx).comment_flash.is_some()),
            "the jump stands flashed"
        );
        let during = cx
            .debug_bounds("comment-card")
            .expect("the card renders flashed");
        assert_eq!(
            (before.size.width, before.size.height),
            (during.size.width, during.size.height),
            "the reserved border keeps the card's box identical: {before:?} -> {during:?}"
        );
    }

    /// A file scattered over two patches renders whole in each, so "the
    /// first patch mentioning the path" would land on the wrong one —
    /// the jump must land on the patch that owns the commented line's
    /// change. The comment sits on the second patch's line; the
    /// reviewer stands on the first.
    #[gpui_kit::test]
    fn a_comment_jump_lands_on_the_patch_owning_its_line(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        // Both patches carry f.txt: the first its line-10 change, the
        // second its line-100 change.
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        settle(cx);
        // The reviewer stands on the first patch.
        assert_eq!(cx.update(|_window, cx| screen.read(cx).selected_chunk), 0);

        // A comment on the second patch's line, jumped to from the first.
        screen.update(cx, |screen, cx| {
            screen.save_comment("f.txt".to_owned(), DiffSide::Modified, 100, 100, "look", cx);
            screen.jump_to_comment("f.txt", DiffSide::Modified, 100, 100, cx);
        });
        settle(cx);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).selected_chunk),
            1,
            "the jump landed on the patch owning line 100, not the first rendering f.txt"
        );
        assert_eq!(
            chunks_highlight(&screen, cx),
            Some(1),
            "the patches highlight followed"
        );
    }

    /// The reviewer's scenario, over the real shape: every chunk
    /// renders the file whole, so a line reads in all of them and only
    /// the owning patch marks it as its change. A comment sits on the
    /// third patch's line; the reviewer wanders to the second; the jump
    /// back must select the third AND light its row — the highlight
    /// follows the contents, never left behind on the patch they
    /// wandered to.
    #[gpui_kit::test]
    fn a_comment_jump_lights_the_owning_patch_among_whole_file_renders(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        // Three patches, each carrying f.txt whole; each owns one line.
        let chunks = [
            whole_file_chunk("f.txt", 3, "NEW_A", 12), // #1 owns line 3
            whole_file_chunk("f.txt", 6, "NEW_B", 12), // #2 owns line 6
            whole_file_chunk("f.txt", 9, "NEW_C", 12), // #3 owns line 9
        ];
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &chunks);
        settle(cx);
        // The reviewer stands on the first patch.
        assert_eq!(cx.update(|_window, cx| screen.read(cx).selected_chunk), 0);

        // A comment on the third patch's line — the one it owns.
        screen.update(cx, |screen, cx| {
            screen.save_comment("f.txt".to_owned(), DiffSide::Modified, 9, 9, "look", cx);
        });
        // The reviewer wanders to the second patch.
        screen.update(cx, |screen, cx| screen.select_chunk(1, cx));
        settle(cx);
        assert_eq!(cx.update(|_window, cx| screen.read(cx).selected_chunk), 1);
        assert_eq!(chunks_highlight(&screen, cx), Some(1));

        // Jump back to the comment: it must land on the third patch —
        // the one owning line 9's change — and light its row.
        screen.update(cx, |screen, cx| {
            screen.jump_to_comment("f.txt", DiffSide::Modified, 9, 9, cx);
        });
        settle(cx);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).selected_chunk),
            2,
            "the jump selected the patch owning line 9, not the one the reviewer wandered to"
        );
        assert_eq!(
            chunks_highlight(&screen, cx),
            Some(2),
            "the patches highlight followed the contents — it did not stay on the second patch"
        );
    }

    /// A long title wraps across lines instead of trailing into an
    /// ellipsis: its row grows to fit the whole title, so the reviewer
    /// reads it at the sidebar's width. The short-titled row beside it
    /// stays one line — the difference is the wrap.
    #[gpui_kit::test]
    fn a_long_patch_title_wraps_rather_than_truncating(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        // A title far too long for one line at the sidebar's width.
        screen.update(cx, |screen, _| {
            if let Some(chunks) = screen.chunks.as_mut() {
                chunks[0].title =
                    "Refactor the authentication module to support OAuth and OpenID".to_owned();
            }
        });
        settle(cx);
        let short = cx
            .debug_bounds("chunk-row-1")
            .expect("the short-titled row");
        let long = cx.debug_bounds("chunk-row-0").expect("the long-titled row");
        assert!(
            long.size.height > short.size.height,
            "the long title wrapped to more lines than the short one ({} vs {})",
            long.size.height,
            short.size.height
        );
    }

    /// The files sidebar's rows wrap the same way: a deeply nested path
    /// reads whole across lines instead of trailing into an ellipsis.
    #[gpui_kit::test]
    fn a_long_file_path_wraps_rather_than_truncating(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        // One chunk carrying two files: a short path and a nested one.
        let mut diff = whole_file_chunk("shrt.rs", 3, "NEW_A", 12);
        diff.push_str(&whole_file_chunk(
            "some/very/long/directory/path/to/a/deeply/nested/source/file.rs",
            3,
            "NEW_B",
            12,
        ));
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[diff]);
        // The files section starts closed; open it to draw its rows.
        screen.update(cx, |screen, cx| {
            screen.files_open = true;
            cx.notify();
        });
        settle(cx);
        let short = cx.debug_bounds("file-row-0").expect("the short-path row");
        let long = cx.debug_bounds("file-row-1").expect("the long-path row");
        assert!(
            long.size.height > short.size.height,
            "the long path wrapped to more lines than the short one ({} vs {})",
            long.size.height,
            short.size.height
        );
    }

    /// A comment whose line the split moved is outdated: the store's
    /// baseline (the line's content at write time) no longer matches the
    /// split, so the verdict set marks it — and a comment whose file
    /// leaves the split entirely is outdated as well.
    #[gpui_kit::test]
    fn a_comment_is_marked_outdated_when_its_line_moves(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
        });
        let stale = |screen: &Entity<ReviewScreen>, cx: &mut gpui_kit::VisualTestContext| {
            cx.update(|_window, cx| {
                screen
                    .read(cx)
                    .comment_outdated
                    .contains("comment-f.txt-modified-10-10")
            })
        };
        assert!(
            !stale(&screen, cx),
            "a comment on unchanged content stands fresh"
        );

        // The split moves on: line 10 now reads TEN2. The content the
        // comment spoke to changed — the verdict follows.
        screen.update(cx, |screen, cx| {
            screen.chunks = Some(vec![SplitChunk {
                title: "chunk 0".to_owned(),
                diff: chunk_display::fixtures::chunk_patch(10, "TEN2"),
                diff_without_tests: String::new(),
                diff_only_tests: String::new(),
                hunk_ids: vec![0],
                test_hunks: Vec::new(),
            }]);
            screen.refresh_comment_outdated(cx);
        });
        assert!(
            stale(&screen, cx),
            "the moved line marks the comment outdated"
        );

        // And the file leaving the split altogether: the line is gone,
        // the comment is outdated too.
        screen.update(cx, |screen, cx| {
            screen.chunks = Some(Vec::new());
            screen.refresh_comment_outdated(cx);
        });
        assert!(
            stale(&screen, cx),
            "a file gone from the split outdatedes its comments"
        );
    }

    /// The copy control's scope: this review's comments, minus the
    /// outdated ones. A comment whose line moved is left out of the
    /// clipboard; the fresh ones ride with their positions.
    #[gpui_kit::test]
    fn the_copy_control_copies_only_fresh_comments(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        screen.update(cx, |screen, cx| {
            // One comment on each chunk's changed line.
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check ten",
                cx,
            );
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                100,
                100,
                "check hundred",
                cx,
            );
        });
        let fresh = cx.update(|_window, cx| screen.read(cx).copyable_comments().len());
        assert_eq!(
            fresh, 2,
            "both comments stand fresh while the split reads the same"
        );

        // The second chunk moves: its comment goes outdated.
        screen.update(cx, |screen, cx| {
            screen.chunks = Some(vec![
                SplitChunk {
                    title: "chunk 0".to_owned(),
                    diff: chunk_display::fixtures::chunk_patch(10, "TEN"),
                    diff_without_tests: String::new(),
                    diff_only_tests: String::new(),
                    hunk_ids: vec![0],
                    test_hunks: Vec::new(),
                },
                SplitChunk {
                    title: "chunk 1".to_owned(),
                    diff: chunk_display::fixtures::chunk_patch(100, "HUNDRED2"),
                    diff_without_tests: String::new(),
                    diff_only_tests: String::new(),
                    hunk_ids: vec![0],
                    test_hunks: Vec::new(),
                },
            ]);
            screen.refresh_comment_outdated(cx);
        });
        let (copyable, clipboard) = cx.update(|_window, cx| {
            let screen = screen.read(cx);
            (
                screen.copyable_comments().len(),
                screen.current_comments_clipboard(),
            )
        });
        assert_eq!(copyable, 1, "the outdated comment is left out");
        assert!(
            clipboard.contains("check ten"),
            "the fresh comment rides: {clipboard}"
        );
        assert!(
            !clipboard.contains("check hundred"),
            "the outdated one does not: {clipboard}"
        );
    }

    /// The sidebar's sections toggle on their own: the patches list
    /// starts open, files, comments, and the view settings start closed,
    /// and one section's toggle never moves another's state.
    #[gpui_kit::test]
    fn the_sidebar_sections_toggle_on_their_own(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        let sections = |screen: &Entity<ReviewScreen>, cx: &mut gpui_kit::VisualTestContext| {
            cx.update(|_window, cx| {
                let s = screen.read(cx);
                (s.patches_open, s.files_open, s.comments_open, s.view_open)
            })
        };
        let (patches, files, comments, view) = sections(&screen, cx);
        assert!(
            patches && !files && !comments && !view,
            "the patches list starts open; the other sections start closed"
        );

        screen.update(cx, |screen, cx| {
            screen.toggle_sidebar_section(SidebarSection::Files, cx);
        });
        let (patches, files, comments, view) = sections(&screen, cx);
        assert!(
            patches && files && !comments && !view,
            "opening files leaves the other sections be"
        );

        screen.update(cx, |screen, cx| {
            screen.toggle_sidebar_section(SidebarSection::Patches, cx);
        });
        let (patches, files, comments, view) = sections(&screen, cx);
        assert!(
            !patches && files && !comments && !view,
            "patches close on their own"
        );

        screen.update(cx, |screen, cx| {
            screen.toggle_sidebar_section(SidebarSection::Comments, cx);
        });
        let (_, _, comments, view) = sections(&screen, cx);
        assert!(comments && !view, "comments open on their own");

        screen.update(cx, |screen, cx| {
            screen.toggle_sidebar_section(SidebarSection::View, cx);
        });
        let (patches, files, comments, view) = sections(&screen, cx);
        assert!(
            !patches && files && comments && view,
            "the view settings open on their own"
        );
    }

    /// The checks section starts folded like the rest: its header
    /// carries the head's CI standing as the per-state mini-badges,
    /// folded or open, and the rows open under the reviewer's own
    /// click — the toggle moves checks alone, patches standing as
    /// they were.
    #[gpui_kit::test]
    fn the_checks_section_starts_folded(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        let open = cx.update(|_window, cx| screen.read(cx).checks_open);
        assert!(!open, "the section starts folded");
        screen.update(cx, |screen, cx| {
            screen.toggle_sidebar_section(SidebarSection::Checks, cx);
        });
        let (open, patches) = cx.update(|_window, cx| {
            let s = screen.read(cx);
            (s.checks_open, s.patches_open)
        });
        assert!(open, "the toggle opens the checks section");
        assert!(patches, "the patches section stands as it was");
    }

    /// The checks' fetch rides the pull-request review's open and
    /// the guards stand: a working-tree review has no pull request to
    /// read, and a fetch in flight is not queued behind. The repo
    /// stands nowhere near the machine's own — a repository with no
    /// origin fails the fetch before any network.
    #[gpui_kit::test]
    fn the_checks_fetch_rides_the_pull_request_open(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        // The working-tree review: no pull request, nothing to read.
        let (screen, cx) = review_over(
            cx,
            DiffMode::Unified,
            &display,
            std::slice::from_ref(&first),
        );
        settle(cx);
        screen.update(cx, |screen, cx| {
            screen.fetch_checks(cx);
            assert!(
                !screen.checks_fetching,
                "a working-tree review fetches no checks"
            );
        });
        // The pull-request review: the fetch goes out…
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        let repo = crate::testutil::repo_with_branches();
        screen.update(cx, |screen, _| {
            screen.repo_root = repo.path().to_path_buf();
        });
        // The fetch rides the real worker: its answer wakes the awaiting
        // task from the worker's own thread, and the repo has no origin,
        // so the fetch fails fast — parking stands allowed or the test
        // races the landing.
        cx.cx.dispatcher.allow_parking();
        screen.update(cx, |screen, cx| {
            screen.fetch_checks(cx);
            assert!(screen.checks_fetching, "the fetch went out");
            // …and a second call with one in flight stands down.
            screen.fetch_checks(cx);
            assert!(screen.checks_fetching, "the in-flight fetch stands");
        });
    }

    /// The runs awaiting approval stand in the Checks section: their
    /// rows above the check runs, each over its Approve button, and the
    /// header's badge names them even folded — a waiting run carries no
    /// check runs of its own, so the state badges alone would never
    /// stand it up.
    #[gpui_kit::test]
    fn the_awaiting_runs_stand_rows_and_a_header_badge(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        screen.update(cx, |screen, _| {
            screen.split_started = true;
        });
        // The runs stand: the header's badge names them while the
        // section stays folded by default.
        screen.update(cx, |screen, _| {
            screen.pending_runs = Some(vec![PendingWorkflowRun {
                id: 7,
                name: "CI".to_owned(),
                html_url: None,
            }]);
        });
        settle(cx);
        assert!(
            cx.debug_bounds("checks-badge-pending").is_some(),
            "the header's badge stands the awaiting runs while folded"
        );
        // The section opens: the run stands its row over its Approve
        // button, and the approval in flight stands the button's busy
        // state without dropping it.
        screen.update(cx, |screen, cx| {
            screen.toggle_sidebar_section(SidebarSection::Checks, cx);
        });
        settle(cx);
        assert!(
            cx.debug_bounds("pending-run-row-7").is_some(),
            "the awaiting run stands its row"
        );
        assert!(
            cx.debug_bounds("approve-workflow-run-7").is_some(),
            "the row stands its Approve button"
        );
        screen.update(cx, |screen, _| {
            screen.approving_run = Some(7);
        });
        settle(cx);
        assert!(
            cx.debug_bounds("approve-workflow-run-7").is_some(),
            "the approval in flight stands the button's busy state"
        );
    }

    /// The approval rides the row's button: one at a time — the
    /// in-flight run stands the screen's busy state and a second call
    /// stands down until the answer lands. The repo has no origin, so
    /// the approval fails fast; parking stands allowed or the test
    /// races the landing.
    #[gpui_kit::test]
    fn the_workflow_run_approval_rides_one_at_a_time(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        let repo = crate::testutil::repo_with_branches();
        screen.update(cx, |screen, _| {
            screen.repo_root = repo.path().to_path_buf();
        });
        cx.cx.dispatcher.allow_parking();
        screen.update(cx, |screen, cx| {
            screen.approve_workflow_run(7, cx);
            assert_eq!(screen.approving_run, Some(7), "the approval went out");
            // …and a second call with one in flight stands down.
            screen.approve_workflow_run(8, cx);
            assert_eq!(
                screen.approving_run,
                Some(7),
                "the in-flight approval stands, the second never rides"
            );
        });
    }

    /// The whole sidebar folds and unfolds: folded by default stands
    /// open, the fold hides it without touching the sections' own state,
    /// and unfolding brings every section back exactly as it was.
    #[gpui_kit::test]
    fn the_sidebar_folds_away_and_unfolds(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        // Stands open by default, patches section open.
        let folded = cx.update(|_window, cx| screen.read(cx).sidebar_collapsed);
        assert!(!folded, "the sidebar starts unfolded");

        // Open the files section, then fold: the section state stands.
        screen.update(cx, |screen, cx| {
            screen.toggle_sidebar_section(SidebarSection::Files, cx);
        });
        screen.update(cx, |screen, cx| {
            screen.toggle_sidebar_collapsed(cx);
        });
        let state = cx.update(|_window, cx| {
            let s = screen.read(cx);
            (s.sidebar_collapsed, s.patches_open, s.files_open)
        });
        assert!(state.0, "the fold flag stands after folding");
        assert!(
            state.1 && state.2,
            "folding leaves the sections' open state untouched"
        );

        // Unfold: everything comes back as it was.
        screen.update(cx, |screen, cx| {
            screen.toggle_sidebar_collapsed(cx);
        });
        let state = cx.update(|_window, cx| {
            let s = screen.read(cx);
            (s.sidebar_collapsed, s.patches_open, s.files_open)
        });
        assert!(!state.0, "unfolding clears the fold");
        assert!(state.1 && state.2, "the sections stand as they were");
    }

    /// The folded sidebar draws its unfold button and hides the sections;
    /// unfolded, it draws the fold toggle and the sections again.
    #[gpui_kit::test]
    fn the_folded_sidebar_draws_only_its_unfold_button(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        settle(cx);
        // Unfolded: the fold toggle draws, the unfold button does not.
        assert!(
            cx.debug_bounds("sidebar-collapse").is_some(),
            "the unfolded sidebar draws its fold toggle"
        );
        assert!(
            cx.debug_bounds("sidebar-expand").is_none(),
            "the unfold button stands folded away"
        );

        // Fold: the unfold button draws, the sections' toggles do not.
        screen.update(cx, |screen, cx| {
            screen.toggle_sidebar_collapsed(cx);
        });
        settle(cx);
        assert!(
            cx.debug_bounds("sidebar-expand").is_some(),
            "the folded sidebar draws its unfold button"
        );
        assert!(
            cx.debug_bounds("sidebar-patches-toggle").is_none(),
            "the folded sidebar hides its sections"
        );
        assert!(
            cx.debug_bounds("sidebar-collapse").is_none(),
            "the fold toggle is gone with the sections"
        );
    }

    /// The resize edge rides the sidebar's boundary while it stands open
    /// and folds away with it — the slim rail carries no handle.
    #[gpui_kit::test]
    fn the_resize_band_rides_the_sidebar_edge_and_folds_with_it(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        settle(cx);
        assert!(
            cx.debug_bounds("sidebar-resize-band").is_some(),
            "the open sidebar carries a resize edge"
        );
        screen.update(cx, ReviewScreen::toggle_sidebar_collapsed);
        settle(cx);
        assert!(
            cx.debug_bounds("sidebar-resize-band").is_none(),
            "the folded rail carries no resize edge"
        );
    }

    /// The width the reviewer drags to is the width the sidebar takes:
    /// the band's drag lands a width on the screen, and the bar renders
    /// at it — wider here than the default it stood at before.
    #[gpui_kit::test]
    fn the_sidebar_takes_the_width_the_reviewer_dragged_to(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        settle(cx);
        let default_width = cx
            .debug_bounds("review-sidebar")
            .expect("the sidebar draws")
            .size
            .width;
        // The drag's landing: a width held on the screen, as the band's
        // drag-move leaves it.
        screen.update(cx, |screen, cx| {
            screen.sidebar_width = Some(gpui_kit::px(500.));
            cx.notify();
        });
        settle(cx);
        let dragged = cx
            .debug_bounds("review-sidebar")
            .expect("the sidebar draws")
            .size
            .width;
        assert!(
            dragged > default_width,
            "the dragged width widened the sidebar ({dragged} over {default_width})"
        );
    }

    /// The sidebar draws: the four section toggles, the re-generate
    /// control closing the (open) patches list, and — once the comments
    /// section opens — the copy control heading it over the review's
    /// comment rows. A fresh comment carries no tag.
    #[gpui_kit::test]
    fn the_sidebar_draws_its_sections_and_comment_rows(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        settle(cx);
        assert!(
            cx.debug_bounds("sidebar-patches-toggle").is_some(),
            "the patches toggle draws"
        );
        assert!(
            cx.debug_bounds("sidebar-files-toggle").is_some(),
            "the files toggle draws"
        );
        assert!(
            cx.debug_bounds("sidebar-comments-toggle").is_some(),
            "the comments toggle draws"
        );
        assert!(
            cx.debug_bounds("sidebar-view-toggle").is_some(),
            "the view settings toggle draws"
        );
        // The re-generate control closes the patches list, open by
        // default; the copy control heads the comments section, closed
        // by default — so it does not draw yet.
        assert!(
            cx.debug_bounds("regenerate-split").is_some(),
            "the re-generate control closes the open patches list"
        );
        assert!(
            cx.debug_bounds("copy-comments").is_none(),
            "the copy control waits behind the closed comments section"
        );

        // The comments section opens: the copy control heads it, the row
        // renders, fresh and untagged.
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
            screen.comments_open = true;
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("copy-comments").is_some(),
            "the copy control heads the open comments section"
        );
        assert!(
            cx.debug_bounds("comment-row-comment-f.txt-modified-10-10")
                .is_some(),
            "the comment's row draws in the section"
        );
        assert!(
            cx.debug_bounds("comment-outdated-tag").is_none(),
            "a fresh comment carries no tag"
        );
    }

    /// Hosts a review the way the root hosts its pages: the stack
    /// renders the page, so the screen stands as a real nested view.
    struct StackHost {
        stack: Entity<NavStackState>,
    }

    impl Render for StackHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            use gpui_kit::{ParentElement as _, Styled as _, component::v_flex};
            v_flex().size_full().child(
                gpui_kit::base::NavStack::new(&self.stack)
                    .size_full()
                    .overflow_hidden()
                    .item(|page, _, _| page.into_any_element()),
            )
        }
    }

    /// The flash end to end through the real event path: a simulated
    /// mouse click on a sidebar comment row — hit-tested, dispatched,
    /// handled through the row's own click wiring — lands the jump, sets
    /// the flash on the landed comment, and renders its card.
    #[gpui_kit::test]
    fn a_real_click_on_a_comment_row_flashes_the_card(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let worker = worker::spawn();
        let stack = cx.new(|_| NavStackState::new());
        let host_stack = stack.clone();
        let (_host, cx) = cx.add_window_view(move |_, _| StackHost { stack: host_stack });
        let screen = cx.update(|window, cx| {
            let review = cx.new(|cx| {
                ReviewScreen::new(
                    None,
                    stack.clone(),
                    window.window_handle(),
                    worker.clone(),
                    PathBuf::from("."),
                    ReviewTarget::WorkingTree,
                    DiffMode::Unified,
                    Reviewer::default(),
                    cx,
                )
            });
            let weak = review.downgrade();
            review.update(cx, |review, _| review.set_weak_self(weak));
            review
        });
        let chunks = [file_chunk("a.txt", "NEW_A"), file_chunk("b.txt", "NEW_B")];
        screen.update(cx, |screen, cx| {
            screen.loading = false;
            screen.chunks = Some(
                chunks
                    .iter()
                    .enumerate()
                    .map(|(ix, diff)| SplitChunk {
                        title: format!("chunk {ix}"),
                        diff: diff.clone(),
                        diff_without_tests: String::new(),
                        diff_only_tests: String::new(),
                        hunk_ids: vec![0],
                        test_hunks: Vec::new(),
                    })
                    .collect(),
            );
            screen.install_chunk(cx);
            // The comment sits on the second patch's line; the reviewer
            // stands on the first — the click must travel across.
            screen.save_comment("b.txt".to_owned(), DiffSide::Modified, 2, 2, "look", cx);
            screen.comments_open = true;
            cx.notify();
        });
        stack.update(cx, |stack, cx| {
            stack.push(screen.clone(), NavMotion::Immediate, cx);
        });
        settle(cx);

        // The row draws; click it for real, at its center.
        let row = cx
            .debug_bounds("comment-row-comment-b.txt-modified-2-2")
            .expect("the comment row draws");
        cx.simulate_click(row.center(), gpui_kit::Modifiers::default());
        settle(cx);

        let expected = crate::comments::comment_id("b.txt", DiffSide::Modified, 2, 2);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).comment_flash.clone()),
            Some(expected),
            "the real click landed the jump and set the flash"
        );
        assert!(
            cx.debug_bounds("comment-card").is_some(),
            "the flashed card renders in the installed chunk"
        );
    }

    /// The View section carries the diff viewer's settings: the Tests
    /// and layout dropdowns and the wrap switch — closed by default like
    /// the other secondary sections, and drawing its rows once open.
    #[gpui_kit::test]
    fn the_view_section_draws_its_settings_rows(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        settle(cx);
        // Closed by default: the rows wait behind the toggle.
        assert!(
            cx.debug_bounds("view-tests-dropdown").is_none(),
            "the settings rows wait behind the closed section"
        );

        screen.update(cx, |screen, cx| {
            screen.view_open = true;
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("view-tests-dropdown").is_some(),
            "the Tests dropdown draws in the open section"
        );
        assert!(
            cx.debug_bounds("view-layout-dropdown").is_some(),
            "the layout dropdown draws in the open section"
        );
        assert!(
            cx.debug_bounds("view-wrap-switch").is_some(),
            "the wrap switch draws in the open section"
        );
    }

    /// The regenerate dialog carries the context-mode selector,
    /// prefilled with the configured mode: the switch stands for this
    /// split alone — opening the dialog reads the config, it never
    /// writes it.
    #[gpui_kit::test]
    fn the_regen_dialog_opens_on_the_configured_context_mode(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let chunks = [SplitChunk {
            title: "chunk 0".to_owned(),
            diff: file_chunk("a.txt", "NEW_A"),
            diff_without_tests: String::new(),
            diff_only_tests: String::new(),
            hunk_ids: vec![0],
            test_hunks: Vec::new(),
        }];
        let (app, screen, cx) = review_under_root(cx, &chunks);
        // The machine's own config must not decide what the dialog
        // stands at.
        app.update(cx, |app, _| {
            app.config.llm.context_mode = ContextMode::Full;
        });

        let button = cx
            .debug_bounds("regenerate-split")
            .expect("the re-generate control draws");
        cx.simulate_click(button.center(), gpui_kit::Modifiers::default());
        settle(cx);

        assert!(
            cx.debug_bounds("regen-context-mode").is_some(),
            "the dialog carries the context-mode selector"
        );
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).regen_context_mode),
            Some(ContextMode::Full),
            "the selector prefills with the configured mode"
        );
    }

    /// The dialog's selector switches the split's context mode for
    /// real: the dropdown opens on the standing pick, the keyboard
    /// walks it to the other, and the pick lands on the screen — the
    /// config file untouched, the next split stands at the config's
    /// mode again.
    #[gpui_kit::test]
    fn the_regen_dialog_switches_the_context_mode_for_one_split(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let chunks = [SplitChunk {
            title: "chunk 0".to_owned(),
            diff: file_chunk("a.txt", "NEW_A"),
            diff_without_tests: String::new(),
            diff_only_tests: String::new(),
            hunk_ids: vec![0],
            test_hunks: Vec::new(),
        }];
        let (app, screen, cx) = review_under_root(cx, &chunks);
        app.update(cx, |app, _| {
            app.config.llm.context_mode = ContextMode::Minimal;
        });

        let button = cx
            .debug_bounds("regenerate-split")
            .expect("the re-generate control draws");
        cx.simulate_click(button.center(), gpui_kit::Modifiers::default());
        settle(cx);

        // The selector opens its menu on the standing pick.
        let selector = cx
            .debug_bounds("regen-context-mode")
            .expect("the context-mode selector draws");
        cx.simulate_click(selector.center(), gpui_kit::Modifiers::default());
        settle(cx);
        // The keyboard walks Minimal → Full; the confirm lands the
        // menu's pick.
        cx.simulate_keystrokes("down down enter");
        settle(cx);

        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).regen_context_mode),
            Some(ContextMode::Full),
            "the menu's pick lands the switch"
        );
        // The config stands where it was — the switch was this
        // split's alone.
        app.update(cx, |app, _| {
            assert_eq!(app.config.llm.context_mode, ContextMode::Minimal);
        });
    }

    /// A review hosted by the real root app — the way the project screen
    /// hosts it: the screen's weak reaches the root, so it reads the
    /// Tests filter through the same path the dropdowns write. The
    /// filter stands pinned at `With` for the landing install — the
    /// machine's own settings file must not decide what a test installs.
    fn review_under_root<'a>(
        cx: &'a mut gpui_kit::TestAppContext,
        chunks: &[SplitChunk],
    ) -> (
        Entity<RediffApp>,
        Entity<ReviewScreen>,
        &'a mut gpui_kit::VisualTestContext,
    ) {
        // The window's view wears the component `Root` the way the app's
        // own tests build it — the dialog layer and the component's
        // window state ride it. The inner view comes back through the
        // slot; the wrapper is the window's, not the test's business.
        let app_slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = app_slot.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| RediffApp::new(None, window, cx));
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let app = app_slot.borrow().clone().expect("the root view");
        app.update(cx, |app, _| {
            app.ui.tests_filter = TestsFilter::With;
            // The machine's config could stand the startup gate up —
            // it would hold the app in Settings and the stack would
            // never draw.
            app.gate_blocking = false;
        });
        let worker = worker::spawn();
        // The root's own stack: the page rides the same one the real
        // host hands the review, so the root draws it.
        let stack = app.update(cx, |app, _| app.stack.clone());
        let app_weak = app.downgrade();
        let screen = cx.update(|window, cx| {
            let review = cx.new(|cx| {
                ReviewScreen::new(
                    Some(app_weak.clone()),
                    stack.clone(),
                    window.window_handle(),
                    worker.clone(),
                    PathBuf::from("."),
                    ReviewTarget::WorkingTree,
                    DiffMode::Unified,
                    Reviewer::default(),
                    cx,
                )
            });
            let weak_self = review.downgrade();
            review.update(cx, |screen, _| screen.set_weak_self(weak_self));
            review
        });
        screen.update(cx, |screen, cx| {
            screen.loading = false;
            screen.chunks = Some(chunks.to_vec());
            screen.install_chunk(cx);
        });
        // The page stands on the stack the way the project screen puts
        // it there — the root draws what the stack carries, and a
        // dialog test needs the page's controls on screen.
        stack.update(cx, |stack, cx| {
            stack.push(screen.clone(), NavMotion::Immediate, cx);
        });
        settle(cx);
        (app, screen, cx)
    }

    /// The installed diff's file paths, in the order the diff carries
    /// them — what the viewer renders for the selected chunk.
    fn installed_paths(
        screen: &Entity<ReviewScreen>,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> Vec<String> {
        cx.update(|_window, cx| {
            screen
                .read(cx)
                .diff_state
                .read(cx)
                .files()
                .iter()
                .map(|file| file.path().to_string())
                .collect()
        })
    }

    /// The Tests filter over the installed diff — the reviewer's
    /// With / Without / Only. One chunk, two files, one hunk each:
    /// a.txt's hunk (#0) is the test change, b.txt's (#1) production.
    /// `With` installs the chunk whole, `Without` the production view,
    /// `Only` the test view — each switch swaps the rendered variant
    /// in through the root's setting, the way the sidebar's dropdown
    /// writes it.
    #[gpui_kit::test]
    fn the_tests_filter_slices_the_installed_diff(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        // The two rendered sections, exactly as the core renders them:
        // a.txt carries the test hunk, b.txt the production one, and
        // the variants carry each side alone.
        let a_section = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n line 1\n-line 2\n+TEST\n line 3\n";
        let b_section = "diff --git a/b.txt b/b.txt\n--- a/b.txt\n+++ b/b.txt\n@@ -1,3 +1,3 @@\n line 1\n-line 2\n+PROD\n line 3\n";
        let chunks = vec![SplitChunk {
            title: "chunk 0".to_owned(),
            diff: format!("{a_section}{b_section}"),
            diff_without_tests: b_section.to_owned(),
            diff_only_tests: a_section.to_owned(),
            hunk_ids: vec![0, 1],
            test_hunks: vec![0],
        }];
        let (app, screen, cx) = review_under_root(cx, &chunks);
        // With stands: both files installed whole.
        assert_eq!(installed_paths(&screen, cx), vec!["a.txt", "b.txt"]);

        // Without: the test hunk's file drops out, the production one
        // stands.
        app.update(cx, |app, _| app.ui.tests_filter = TestsFilter::Without);
        screen.update(cx, ReviewScreen::apply_tests_filter);
        assert_eq!(installed_paths(&screen, cx), vec!["b.txt"]);

        // Only: the reverse — just the test hunk's file stands.
        app.update(cx, |app, _| app.ui.tests_filter = TestsFilter::Only);
        screen.update(cx, ReviewScreen::apply_tests_filter);
        assert_eq!(installed_paths(&screen, cx), vec!["a.txt"]);

        // With again: the whole diff returns.
        app.update(cx, |app, _| app.ui.tests_filter = TestsFilter::With);
        screen.update(cx, ReviewScreen::apply_tests_filter);
        assert_eq!(installed_paths(&screen, cx), vec!["a.txt", "b.txt"]);
    }

    /// The Tests filter moves the selection off a chunk it hides: the
    /// reviewer stands on a pure-test chunk; `Without` hides it, and the
    /// selection lands on the first visible chunk — its diff installed
    /// in place of the hidden one's. `Only` reverses it.
    #[gpui_kit::test]
    fn the_tests_filter_moves_the_selection_off_a_hidden_chunk(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        // The test chunk is nothing but tests: its production view is
        // empty (and the filter hides it under `Without` anyway), its
        // test view carries the file. The production chunk carries no
        // tests, so its variants stand empty — `Without` is its whole
        // diff, `Only` hides it.
        let t_section = "diff --git a/t.txt b/t.txt\n--- a/t.txt\n+++ b/t.txt\n@@ -1,3 +1,3 @@\n line 1\n-line 2\n+TEST\n line 3\n";
        let p_section = "diff --git a/p.txt b/p.txt\n--- a/p.txt\n+++ b/p.txt\n@@ -1,3 +1,3 @@\n line 1\n-line 2\n+PROD\n line 3\n";
        let test_chunk = SplitChunk {
            title: "tests only".to_owned(),
            diff: t_section.to_owned(),
            diff_without_tests: String::new(),
            diff_only_tests: t_section.to_owned(),
            hunk_ids: vec![0],
            test_hunks: vec![0],
        };
        let prod_chunk = SplitChunk {
            title: "production".to_owned(),
            diff: p_section.to_owned(),
            diff_without_tests: String::new(),
            diff_only_tests: String::new(),
            hunk_ids: vec![0],
            test_hunks: vec![],
        };
        let (app, screen, cx) = review_under_root(cx, &[test_chunk, prod_chunk]);
        // With: the reviewer stands on chunk 0 — the test chunk — and
        // both chunks count as visible.
        assert_eq!(cx.update(|_window, cx| screen.read(cx).selected_chunk), 0);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).chunk_counts(cx)),
            (2, 2)
        );

        // Without: chunk 0 is nothing but tests — hidden; the selection
        // moves to chunk 1 and installs its diff.
        app.update(cx, |app, _| app.ui.tests_filter = TestsFilter::Without);
        screen.update(cx, ReviewScreen::apply_tests_filter);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).selected_chunk),
            1,
            "the selection moved off the hidden chunk"
        );
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).chunk_counts(cx)),
            (2, 1),
            "one chunk of two stands"
        );
        assert_eq!(installed_paths(&screen, cx), vec!["p.txt"]);

        // Only: the reverse — chunk 1 drops out, the selection returns
        // to the test chunk.
        app.update(cx, |app, _| app.ui.tests_filter = TestsFilter::Only);
        screen.update(cx, ReviewScreen::apply_tests_filter);
        assert_eq!(cx.update(|_window, cx| screen.read(cx).selected_chunk), 0);
        assert_eq!(installed_paths(&screen, cx), vec!["t.txt"]);
    }

    /// The reported bug: a chunk whose hunks spread over several
    /// clusters in one file — `api.py` carries two production clusters
    /// (0, 1), `test_api.py` two test clusters (3, 4). Each file
    /// renders as one whole-file `@@` section, so the chunk's two
    /// sections cannot map onto its four ids: slicing the text would
    /// pass the whole diff through and leave the pytest hunks on
    /// screen under `Without`. The core renders the filter's views at
    /// split time — the chunk carries them — and `Without` installs
    /// the production file alone while `Only` installs the test file
    /// alone.
    #[gpui_kit::test]
    fn the_tests_filter_hides_tests_a_file_spread_over_clusters(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        // The two rendered sections, exactly as the core renders them:
        // whole-file sections with the chunk's own edits marked.
        let api_section = "diff --git a/api.py b/api.py\n--- a/api.py\n+++ b/api.py\n@@ -1,10 +1,10 @@\n-old1\n+new1\n ctx2\n ctx3\n ctx4\n ctx5\n ctx6\n ctx7\n ctx8\n ctx9\n-old2\n+new2\n";
        let test_section = "diff --git a/test_api.py b/test_api.py\n--- a/test_api.py\n+++ b/test_api.py\n@@ -1,10 +1,10 @@\n-t_old1\n+n_new1\n ctx2\n ctx3\n ctx4\n ctx5\n ctx6\n ctx7\n ctx8\n ctx9\n-t_old2\n+n_new2\n";
        let chunk = SplitChunk {
            title: "api scheduler".to_owned(),
            diff: format!("{api_section}{test_section}"),
            diff_without_tests: api_section.to_owned(),
            diff_only_tests: test_section.to_owned(),
            hunk_ids: vec![0, 1, 3, 4],
            test_hunks: vec![3, 4],
        };
        let (app, screen, cx) = review_under_root(cx, &[chunk]);
        // With stands: both files install.
        assert_eq!(installed_paths(&screen, cx), vec!["api.py", "test_api.py"]);

        // Without: the pytest file drops out whole — the reported case.
        app.update(cx, |app, _| app.ui.tests_filter = TestsFilter::Without);
        screen.update(cx, ReviewScreen::apply_tests_filter);
        assert_eq!(
            installed_paths(&screen, cx),
            vec!["api.py"],
            "the test hunks a file spread over clusters must not survive Without"
        );

        // Only: just the test file stands.
        app.update(cx, |app, _| app.ui.tests_filter = TestsFilter::Only);
        screen.update(cx, ReviewScreen::apply_tests_filter);
        assert_eq!(installed_paths(&screen, cx), vec!["test_api.py"]);
    }

    /// The inline card carries the tag once its comment goes outdated —
    /// the split moves the line, the verdict lands, the tag follows.
    #[gpui_kit::test]
    fn an_outdated_inline_card_carries_the_warning_tag(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
        });
        settle(cx);
        assert!(
            cx.debug_bounds("comment-card").is_some(),
            "the card renders under its line"
        );
        assert!(
            cx.debug_bounds("comment-outdated-tag").is_none(),
            "a fresh card carries no tag"
        );

        // The split moves the line: the verdict lands, the tag follows.
        screen.update(cx, |screen, cx| {
            screen.chunks = Some(vec![SplitChunk {
                title: "chunk 0".to_owned(),
                diff: chunk_display::fixtures::chunk_patch(10, "TEN2"),
                diff_without_tests: String::new(),
                diff_only_tests: String::new(),
                hunk_ids: vec![0],
                test_hunks: Vec::new(),
            }]);
            screen.refresh_comment_outdated(cx);
        });
        settle(cx);
        assert!(
            cx.debug_bounds("comment-outdated-tag").is_some(),
            "the outdated card carries the outlined warning tag"
        );
    }

    /// The find bar's current match index — `usize::MAX` while the bar
    /// is closed.
    fn find_current(screen: &Entity<ReviewScreen>, cx: &mut gpui_kit::VisualTestContext) -> usize {
        cx.update(|_window, cx| {
            screen
                .read(cx)
                .find
                .as_ref()
                .map_or(usize::MAX, |find| find.current)
        })
    }

    /// The find bar's match count — 0 while the bar is closed.
    fn find_matches_len(
        screen: &Entity<ReviewScreen>,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> usize {
        cx.update(|_window, cx| {
            screen
                .read(cx)
                .find
                .as_ref()
                .map_or(0, |find| find.matches.len())
        })
    }

    /// The find bar end to end: opening it focuses the input, typing
    /// scans the installed diff, the step keys walk the matches with
    /// wraparound, and ESC closes the bar.
    #[gpui_kit::test]
    fn the_find_bar_scans_steps_and_closes(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);

        // The root routes Ctrl/Cmd+F to `start_find`; the test calls the
        // method the handler calls.
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| screen.start_find(window, cx));
        });
        settle(cx);

        // Typing scans the installed chunk: the hunk's context lines
        // repeat "line 1" across the change.
        cx.simulate_input("line 1");
        let len = find_matches_len(&screen, cx);
        assert!(len >= 2, "the query scans several matches: {len}");

        // Enter in the input steps the matches — the bar's capture, not
        // the input's own handling: next advances, previous walks back,
        // and previous from the first wraps to the last.
        cx.simulate_keystrokes("enter");
        assert_eq!(find_current(&screen, cx), 1, "Enter steps the match");
        cx.simulate_keystrokes("shift-enter");
        assert_eq!(find_current(&screen, cx), 0, "Shift+Enter walks back");
        cx.simulate_keystrokes("shift-enter");
        assert_eq!(
            find_current(&screen, cx),
            len - 1,
            "previous wraps to the last match"
        );

        // ESC closes the bar while its input holds focus.
        let closed =
            cx.update(|window, cx| screen.update(cx, |screen, cx| screen.escape_find(window, cx)));
        assert!(closed, "ESC closes the find bar");
        assert_eq!(find_current(&screen, cx), usize::MAX, "the bar is gone");
    }

    /// The bar's matches belong to the installed diff: switching chunks
    /// rescans under the standing query. The first chunk's marker is
    /// absent from the second's diff — the bar counts no results.
    #[gpui_kit::test]
    fn the_find_bar_rescans_when_the_chunk_switches(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| screen.start_find(window, cx));
        });
        settle(cx);
        cx.simulate_input("TEN");
        assert_eq!(find_matches_len(&screen, cx), 1, "the marker matches once");

        // Away to the second chunk: its diff carries no TEN.
        screen.update(cx, |screen, cx| screen.select_chunk(1, cx));
        settle(cx);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).last_installed_chunk),
            1,
            "the trip installed the second chunk"
        );
        assert_eq!(find_matches_len(&screen, cx), 0, "the rescan finds nothing");
    }

    /// Arrow steps over the chunks sidebar — what the root's capture
    /// routes while the search or the root handle holds focus: the
    /// stepped chunk installs immediately, clamped at both ends.
    #[gpui_kit::test]
    fn arrow_steps_install_chunks_through_the_sidebar(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);

        screen.update(cx, |screen, cx| screen.navigate_chunks(true, cx));
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).selected_chunk),
            1,
            "the step lands on the next chunk"
        );
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).last_installed_chunk),
            1,
            "the stepped chunk installs"
        );

        // Clamped at the last row: it stays put.
        screen.update(cx, |screen, cx| screen.navigate_chunks(true, cx));
        assert_eq!(cx.update(|_window, cx| screen.read(cx).selected_chunk), 1);

        // And back down.
        screen.update(cx, |screen, cx| screen.navigate_chunks(false, cx));
        assert_eq!(cx.update(|_window, cx| screen.read(cx).selected_chunk), 0);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).last_installed_chunk),
            0,
            "the trip back installs the first chunk"
        );
    }

    /// The topbar query reaches the diff's own text: content and paths
    /// (which ride in the diff's headers) match like titles do.
    #[gpui_kit::test]
    fn the_topbar_query_reaches_diff_content(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        screen.update(cx, |screen, cx| {
            // Content, case-folded.
            screen.chunk_query = "ten".to_owned();
            assert_eq!(screen.searchable_chunk_indices(cx), vec![0]);
            screen.chunk_query = "hundred".to_owned();
            assert_eq!(screen.searchable_chunk_indices(cx), vec![1]);
            // Paths: both chunks' diffs carry f.txt.
            screen.chunk_query = "f.txt".to_owned();
            assert_eq!(screen.searchable_chunk_indices(cx), vec![0, 1]);
            screen.chunk_query = String::new();
            assert_eq!(screen.searchable_chunk_indices(cx), vec![0, 1]);
        });
    }

    /// The loading pane stands its way out: while the split runs, the
    /// spinner carries the Cancel button under the mood line — the
    /// status bar is what says what runs.
    #[gpui_kit::test]
    fn the_loading_pane_draws_the_cancel_button(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (_screen, cx, _cancel) = loading_over(cx);
        settle(cx);
        assert!(
            cx.debug_bounds("cancel-split").is_some(),
            "the running split draws its Cancel button under the mood line"
        );
    }

    /// The cancel trip: the dispatch's token fires — the worker aborts
    /// the split with it — and the page pops home, the back button's
    /// own trip, landing on the page underneath.
    #[gpui_kit::test]
    fn cancel_split_fires_the_token_and_pops_home(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (screen, cx, cancel) = loading_over(cx);
        screen.update(cx, ReviewScreen::cancel_split);
        assert!(cancel.is_cancelled(), "the dispatch's cancel token fired");
        let stack = cx.update(|_window, cx| screen.read(cx).stack.clone());
        let on_under = cx.update(|_window, cx| {
            stack
                .read(cx)
                .current()
                .cloned()
                .is_some_and(|view| view.downcast::<UnderPage>().is_ok())
        });
        assert!(on_under, "the page went home to the one underneath");
    }

    /// The guard: a review that is not splitting cancels nothing — the
    /// button and ESC only ever reach a running dispatch.
    #[gpui_kit::test]
    fn a_finished_review_cancels_nothing(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (screen, cx, cancel) = loading_over(cx);
        screen.update(cx, |screen, _| screen.loading = false);
        screen.update(cx, ReviewScreen::cancel_split);
        assert!(!cancel.is_cancelled(), "the token stands un-fired");
        let stack = cx.update(|_window, cx| screen.read(cx).stack.clone());
        let still_review = cx.update(|_window, cx| {
            stack
                .read(cx)
                .current()
                .cloned()
                .is_some_and(|view| view.downcast::<ReviewScreen>().is_ok())
        });
        assert!(still_review, "the page did not move");
    }

    /// The blocked pane: a review blocked on an unfetched base stands
    /// with the fetch button — the reviewer's decision, made in-app —
    /// instead of a dead-end error; an unblocked review carries no
    /// such button.
    #[gpui_kit::test]
    fn the_blocked_review_offers_the_base_fetch(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        // Not blocked: the diff stands, and no fetch button with it.
        settle(cx);
        assert!(
            cx.debug_bounds("fetch-base-branch").is_none(),
            "an unblocked review carries no fetch button"
        );
        // The block lands: the pane stands with the button.
        screen.update(cx, |screen, cx| {
            screen.blocked = Some((
                "pull request #1 cannot be reviewed yet — the base branch `main` \
                 has changes that have not been fetched from `origin`; \
                 `git fetch origin main` lands them"
                    .to_owned(),
                "main".to_owned(),
            ));
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("fetch-base-branch").is_some(),
            "the fetch button stands on the blocked pane"
        );
    }

    /// A pull-request review's target: the shape the picker hands the
    /// review page for a PR row.
    fn pr_target() -> ReviewTarget {
        ReviewTarget::PullRequest {
            number: 12,
            title: "Add a thing".to_owned(),
            base: "main".to_owned(),
        }
    }

    /// The pull-request section exists for pull-request reviews alone:
    /// a working-tree review carries no toggle, a PR review carries it
    /// at the sidebar's bottom.
    #[gpui_kit::test]
    fn the_pull_request_section_exists_for_pull_requests_alone(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        // The working-tree review: no PR section at all.
        let (_screen, cx) = review_over(
            cx,
            DiffMode::Unified,
            &display,
            std::slice::from_ref(&first),
        );
        settle(cx);
        assert!(
            cx.debug_bounds("sidebar-pr-toggle").is_none(),
            "a working-tree review carries no pull-request section"
        );
        // The pull-request review: the section stands — the page over
        // the diff, the split having run.
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        screen.update(cx, |screen, _| {
            screen.split_started = true;
        });
        settle(cx);
        assert!(
            cx.debug_bounds("sidebar-pr-toggle").is_some(),
            "a pull-request review carries the section"
        );
        // It starts closed like the other secondary sections.
        let open = cx.update(|_window, cx| screen.read(cx).pr_open);
        assert!(!open, "the pull-request section starts closed");
    }

    /// The discussion fetch stands on the pull-request review's open:
    /// the session's start fires the fetch — a working-tree review has
    /// no request to fetch, and a fetch in flight is not queued behind.
    #[gpui_kit::test]
    fn the_discussion_fetch_rides_the_reviews_open(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        // The working-tree review: no request, nothing to fetch.
        let (screen, cx) = review_over(
            cx,
            DiffMode::Unified,
            &display,
            std::slice::from_ref(&first),
        );
        settle(cx);
        screen.update(cx, |screen, cx| {
            screen.fetch_discussion(cx);
            assert!(
                !screen.discussion_fetching,
                "a working-tree review fetches no discussion"
            );
            screen.fetch_reviews(cx);
            assert!(
                !screen.reviews_fetching,
                "a working-tree review fetches no reviews"
            );
        });
        // The pull-request review: the fetch goes out…
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        // The repo stands nowhere near the machine's own: the GitHub
        // jobs ride `repo_root`, and a repository with no origin fails
        // the context before any network — the git read alone refuses it.
        let repo = crate::testutil::repo_with_branches();
        screen.update(cx, |screen, _| {
            screen.repo_root = repo.path().to_path_buf();
        });
        settle(cx);
        // The fetches ride the real worker: their answers wake the
        // awaiting tasks from the worker's own thread, and the test
        // scheduler records such a wake as non-determinism unless
        // parking stands allowed. The repo has no origin, so the fetches
        // fail fast — without this the test races them: a reply landing
        // inside the window panics the scheduler, a late one passes.
        cx.cx.dispatcher.allow_parking();
        screen.update(cx, |screen, cx| {
            screen.fetch_discussion(cx);
            assert!(screen.discussion_fetching, "the fetch went out");
            // …and a second call with one in flight stands down.
            screen.fetch_discussion(cx);
            assert!(screen.discussion_fetching, "the in-flight fetch stands");
            // The reviews ride the open the same way: the fetch goes
            // out, and a second call with one in flight stands down.
            screen.fetch_reviews(cx);
            assert!(screen.reviews_fetching, "the reviews fetch went out");
            screen.fetch_reviews(cx);
            assert!(
                screen.reviews_fetching,
                "the in-flight reviews fetch stands"
            );
        });
    }

    /// A pull-request review's first open stands on the diff: the
    /// split dispatches at once like every other review's, and the
    /// description's and the reviews' fetches ride beside it — the
    /// header carries the description once and the sidebar lists the
    /// reviews. The working-tree review splits at once the same way.
    #[gpui_kit::test]
    fn the_first_open_splits_at_once(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        // The pull-request review: the open dispatches the split — the
        // spinner takes the page — and the fetches ride beside it.
        // (The assertions ride synchronously: the dispatch is what the
        // open owes — the fetches' failure lands on their own states,
        // the split standing dispatched all the same.)
        let (screen, cx) = review_over_target(
            cx,
            DiffMode::Unified,
            pr_target(),
            &display,
            std::slice::from_ref(&first),
        );
        // The repo stands nowhere near the machine's own: a repository
        // with no origin fails the fetches before any network.
        let repo = crate::testutil::repo_with_branches();
        screen.update(cx, |screen, _| {
            screen.repo_root = repo.path().to_path_buf();
        });
        // The open's fetches — and the review job dispatched below —
        // ride the real worker: their answers wake the awaiting tasks
        // from the worker's own thread, which the test scheduler records
        // as non-determinism unless parking stands allowed. The repo has
        // no origin, so the jobs fail fast — without this the test races
        // them.
        cx.cx.dispatcher.allow_parking();
        let (started, loading, fetching, reviews_fetching) = screen.update(cx, |screen, cx| {
            assert!(screen.start(cx), "the open stands");
            (
                screen.split_started,
                screen.loading,
                screen.discussion_fetching,
                screen.reviews_fetching,
            )
        });
        assert!(started, "the split dispatches at the open");
        assert!(loading, "the spinner takes the page");
        assert!(fetching, "the discussion fetch rides the open");
        assert!(
            reviews_fetching,
            "the reviews fetch rides the open too — the header's badge reads them"
        );
        // Every review splits at once: the working-tree review's open
        // dispatches the review job — the spinner takes the page.
        let (screen, cx) = review_over(
            cx,
            DiffMode::Unified,
            &display,
            std::slice::from_ref(&first),
        );
        screen.update(cx, |screen, cx| {
            assert!(screen.start(cx), "the open stands");
            assert!(screen.loading, "every review splits at once");
        });
    }

    /// The page stands on the diff from the open — no tab bar rides it,
    /// the diff's sidebar stands beside it — and the pull request's
    /// description stands rendered nowhere on it: the fetch's answer
    /// lands and the page stands unchanged.
    #[gpui_kit::test]
    fn the_page_stands_on_the_diff_from_the_open(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        settle(cx);
        assert!(
            cx.debug_bounds("review-tabs").is_none(),
            "no tab bar rides the page"
        );
        assert!(
            cx.debug_bounds("sidebar-patches-toggle").is_some(),
            "the diff's sidebar stands from the open"
        );
        // The description lands: the page stands unchanged — no
        // description rides it, the header's row the whole of it.
        screen.update(cx, |screen, _| {
            screen.note_discussion_landed(PullRequestDiscussion {
                body: "Fixes the thing.".to_owned(),
                author: "octo".to_owned(),
                author_avatar: None,
                created_at: "2026-12-01T10:00:00Z".to_owned(),
            });
        });
        settle(cx);
        assert!(
            cx.debug_bounds("pr-description").is_none(),
            "the description stands nowhere on the page"
        );
    }

    /// The sections' fetch states: a fetch that has landed stands
    /// refreshed by the root's update, and a refresh in flight is not
    /// queued behind. The description and the reviews stand on their
    /// own footing: one's state never gates the other's.
    #[gpui_kit::test]
    fn the_discussion_fetch_states_stand_the_section_up(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        // The repo stands nowhere near the machine's own: a repository
        // with no origin fails the fetch before any network.
        let repo = crate::testutil::repo_with_branches();
        screen.update(cx, |screen, _| {
            screen.repo_root = repo.path().to_path_buf();
        });
        // The refreshes ride the real worker: their answers wake the
        // awaiting tasks from the worker's own thread, and the test
        // scheduler records such a wake as non-determinism unless
        // parking stands allowed. The repo has no origin, so the fetches
        // fail fast — without this the test races them: a reply landing
        // inside the window panics the scheduler, a late one passes.
        cx.cx.dispatcher.allow_parking();
        screen.update(cx, |screen, cx| {
            // Never fetched: the root's update has nothing to refresh.
            screen.note_pr_request_updated(cx);
            assert!(
                !screen.discussion_fetching,
                "an unfetched section is not refreshed"
            );
            assert!(!screen.reviews_fetching, "neither is an unfetched one");
            // Fetched: the update dispatches a refresh…
            screen.discussion_fetched = true;
            screen.note_pr_request_updated(cx);
            assert!(
                screen.discussion_fetching,
                "the update refreshed the fetched section"
            );
            assert!(
                !screen.reviews_fetching,
                "the unfetched reviews stand until their fetch lands"
            );
            // …and a refresh in flight is not queued behind: a second
            // update stands down.
            screen.note_pr_request_updated(cx);
            assert!(screen.discussion_fetching, "the in-flight refresh stands");
            // The reviews ride their own footing: once fetched, the
            // same update refreshes them while the description's
            // refresh stands in flight.
            screen.reviews_fetched = true;
            screen.note_pr_request_updated(cx);
            assert!(
                screen.reviews_fetching,
                "the update refreshed the fetched reviews"
            );
            assert!(
                screen.discussion_fetching,
                "the description's refresh stands"
            );
        });
    }

    /// The root's head-move news raises the outdated banner on the
    /// review page — a banner already standing needs no second raise,
    /// and a target that is no pull request has no head to move.
    #[gpui_kit::test]
    fn a_head_move_raises_the_outdated_banner(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over_target(
            cx,
            DiffMode::Unified,
            pr_target(),
            &display,
            std::slice::from_ref(&first),
        );
        screen.update(cx, |screen, cx| {
            screen.note_pr_head_moved(cx);
            assert!(screen.outdated, "the head move raised the banner");
            // A banner already standing needs no second raise.
            screen.note_pr_head_moved(cx);
            assert!(screen.outdated, "the standing banner stands");
        });
        // A working-tree review has no head to move.
        let (screen, cx) = review_over(
            cx,
            DiffMode::Unified,
            &display,
            std::slice::from_ref(&first),
        );
        screen.update(cx, |screen, cx| {
            screen.note_pr_head_moved(cx);
            assert!(!screen.outdated, "a non-pull-request review stands");
        });
    }

    /// The outdated banner's escapes stand only while they have
    /// something to do: the staged review's re-split rides on the
    /// index's move — a re-split of an unchanged index re-splits the
    /// same diff — and its stage-all on files standing outside the
    /// index. The pull-request review carries the re-split alone: its
    /// review reads fetched commits, so the checkout's index is no
    /// review source there.
    #[gpui_kit::test]
    fn the_outdated_banner_carries_its_escapes(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(
            cx,
            DiffMode::Unified,
            &display,
            std::slice::from_ref(&first),
        );
        // The index moved and files stand outside it: both escapes.
        screen.update(cx, |screen, cx| {
            screen.outdated = true;
            screen.staged_moved = true;
            screen.leftovers = 2;
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("resplit-outdated").is_some(),
            "the index moved: the re-split stands"
        );
        assert!(
            cx.debug_bounds("stage-all-resplit").is_some(),
            "files stand outside the index: the stage-all stands beside it"
        );
        // The index moved, nothing outside it: the re-split alone — a
        // stage-all would stage nothing.
        screen.update(cx, |screen, cx| {
            screen.leftovers = 0;
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("resplit-outdated").is_some(),
            "the index moved: the re-split stands"
        );
        assert!(
            cx.debug_bounds("stage-all-resplit").is_none(),
            "nothing outside the index: the stage-all stands down"
        );
        // Files outside the index, the index standing: the stage-all
        // alone — a pure re-split would re-split the same diff.
        screen.update(cx, |screen, cx| {
            screen.staged_moved = false;
            screen.leftovers = 1;
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("resplit-outdated").is_none(),
            "the index never moved: the pure re-split stands down"
        );
        assert!(
            cx.debug_bounds("stage-all-resplit").is_some(),
            "files stand outside the index: the stage-all stands alone"
        );
        // The pull-request review: the re-split alone — its news is the
        // head's move, and the checkout's index is no review source.
        let (screen, cx) = review_over_target(
            cx,
            DiffMode::Unified,
            pr_target(),
            &display,
            std::slice::from_ref(&first),
        );
        screen.update(cx, |screen, cx| {
            screen.outdated = true;
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("resplit-outdated").is_some(),
            "the pull request's banner carries the re-split"
        );
        assert!(
            cx.debug_bounds("stage-all-resplit").is_none(),
            "…and no stage-all beside it: the index is no review source there"
        );
    }

    /// The watcher's verdict over the baselines: the banner stands when
    /// the index moved — the re-split's news — or when files stand
    /// outside the index that the split never baselined, while some
    /// still stand — the stage-all's news. The two news are judged
    /// apart: a leftovers-only move carries no re-split (the index
    /// never moved; a pure re-split would re-split the same diff), and
    /// an index-only move carries no leftovers. Leftovers that emptied
    /// away are no news, and a failed baseline or read keeps its
    /// dimension quiet.
    #[test]
    fn the_watch_verdict_judges_the_two_news_apart() {
        use super::session::watch_verdict;

        // Nothing moved: no banner.
        assert_eq!(watch_verdict(Some("a"), Some("a"), Some(0), Some(0)), None);
        // The index moved: the banner stands, the re-split's news — and
        // the leftovers ride whatever count stands.
        assert_eq!(
            watch_verdict(Some("a"), Some("b"), Some(0), Some(0)),
            Some((true, 0))
        );
        assert_eq!(
            watch_verdict(Some("a"), Some("b"), Some(0), Some(2)),
            Some((true, 2))
        );
        // Files appeared outside the index, the index standing: the
        // banner stands, the stage-all's news alone.
        assert_eq!(
            watch_verdict(Some("a"), Some("a"), Some(0), Some(1)),
            Some((false, 1))
        );
        // The leftovers moved while some still stand: the stage-all's
        // news alone.
        assert_eq!(
            watch_verdict(Some("a"), Some("a"), Some(2), Some(1)),
            Some((false, 1))
        );
        // The leftovers emptied away, the index standing: no news —
        // nothing stands outside the index to fold in.
        assert_eq!(watch_verdict(Some("a"), Some("a"), Some(2), Some(0)), None);
        // Both news at once: the banner carries both.
        assert_eq!(
            watch_verdict(Some("a"), Some("b"), Some(0), Some(1)),
            Some((true, 1))
        );
        // A failed baseline or read keeps its dimension quiet — the
        // index's move still stands on its own.
        assert_eq!(
            watch_verdict(Some("a"), None, Some(0), Some(1)),
            Some((true, 1))
        );
        assert_eq!(watch_verdict(Some("a"), Some("a"), None, Some(1)), None);
        assert_eq!(watch_verdict(Some("a"), Some("a"), Some(0), None), None);
    }

    /// The banner's stage-all escape runs the whole workflow: `git
    /// add -A` through the worker — the leftover file lands in the
    /// index — and the re-split rides with the stage's success. The
    /// screen's worker holds no session, so the fresh dispatch answers
    /// "no project is open" and the reply drops off the page — the
    /// dispatch having run (the loading state standing) is the proof
    /// the stage carried the review along.
    #[gpui_kit::test]
    fn the_banner_stage_all_stages_and_resplits(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let repo = crate::testutil::repo_with_branches();
        // The leftover: an untracked file `git add -A` picks up.
        std::fs::write(repo.path().join("leftover.txt"), "content\n").expect("writes the leftover");
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(
            cx,
            DiffMode::Unified,
            &display,
            std::slice::from_ref(&first),
        );
        // The stage rides the real repository, not the test's `.` — and
        // the banner stands over the leftover's news: files outside the
        // index, the index itself never having moved.
        screen.update(cx, |screen, _| {
            screen.repo_root = repo.path().to_path_buf();
            screen.outdated = true;
            screen.staged_moved = false;
            screen.leftovers = 1;
        });
        // The worker is a real thread: parking stands allowed for the
        // wakes its replies trigger.
        cx.cx.dispatcher.allow_parking();

        // The click: the flag stands with the job out.
        cx.update(|_window, cx| {
            screen.update(cx, ReviewScreen::stage_all_and_resplit);
        });
        let staging = cx.update(|_window, cx| screen.read(cx).staging);
        assert!(staging, "the screen's stage flag stands with the click");

        // A second click while one runs stands down — no duplicate job
        // queued.
        cx.update(|_window, cx| {
            screen.update(cx, ReviewScreen::stage_all_and_resplit);
        });
        let staging = cx.update(|_window, cx| screen.read(cx).staging);
        assert!(
            staging,
            "the guarded second click leaves the stage standing"
        );

        // The landing carries the flag down. Each turn parks and draws —
        // the draws give the worker's real git process its wall-clock
        // time to run, the same mix the picker's stage test rides.
        let mut staging = true;
        for _ in 0..200 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
            staging = cx.update(|_window, cx| screen.read(cx).staging);
            if !staging {
                break;
            }
        }
        assert!(!staging, "the stage's landing carries the flag down");

        // The leftover stands in the index: `git add -A` landed.
        let out = std::process::Command::new("git")
            .args([
                "-C",
                repo.path().to_str().expect("utf8 path"),
                "diff",
                "--cached",
                "--no-ext-diff",
                "--name-only",
            ])
            .output()
            .expect("git runs");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("leftover.txt"),
            "the stage-all landed the leftover file into the index"
        );

        // And the re-split rode the stage's success: the review
        // dispatched again — the loading state stands. (The screen sits
        // off the test stack, so the session-less worker's reply drops;
        // the dispatch having run is what the stage carried along.)
        let loading = cx.update(|_window, cx| screen.read(cx).loading);
        assert!(
            loading,
            "the stage's success carried the re-split along: the review dispatched again"
        );
    }

    /// One review for the tests: the verdict and the message — the
    /// fixture's shape the fetch would land from GitHub.
    fn review_fixture(id: u64, state: ReviewState, body: &str) -> PullRequestReview {
        PullRequestReview {
            id,
            author: "octo".to_owned(),
            avatar_url: None,
            state,
            body: body.to_owned(),
            submitted_at: Some("2026-12-01T10:00:00Z".to_owned()),
            comments: Vec::new(),
        }
    }

    /// The header's verdict badge: the request's verdict stands — an
    /// approval, or the blocking request for changes — and a request
    /// carrying no verdict stands no badge.
    #[gpui_kit::test]
    fn the_header_carries_the_request_verdict(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        // No reviews yet: no verdict to show.
        settle(cx);
        assert!(
            cx.debug_bounds("pr-verdict-tag").is_none(),
            "a request carrying no review stands no verdict"
        );
        // An approval: the badge stands — the page's standing one.
        screen.update(cx, |screen, cx| {
            screen.note_reviews_landed(
                vec![review_fixture(80, ReviewState::Approved, "Looks good.")],
                cx,
            );
        });
        settle(cx);
        assert!(
            cx.debug_bounds("pr-verdict-tag").is_some(),
            "the approval stands the header's badge"
        );
        // A request for changes beside it: the blocking verdict wins —
        // GitHub's merge box doing the same.
        screen.update(cx, |screen, cx| {
            screen.note_reviews_landed(
                vec![
                    review_fixture(80, ReviewState::Approved, "Looks good."),
                    review_fixture(81, ReviewState::ChangesRequested, "Fix it."),
                ],
                cx,
            );
        });
        settle(cx);
        assert!(
            cx.debug_bounds("pr-verdict-tag").is_some(),
            "the blocking verdict stands the badge all the same"
        );
    }

    /// The open stands the cached reviews up: the request's last
    /// fetched reviews render at once — the session's fetch replacing
    /// them when they land — and an answer already standing outranks
    /// the cache: this session's fetch is fresher than the last one
    /// stored.
    #[gpui_kit::test]
    fn the_cached_reviews_stand_up_at_the_open(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = crate::testutil::repo_with_branches();
        screen.update(cx, |screen, _| {
            screen.repo_root = repo.path().to_path_buf();
        });
        // The stored answer: the request's last fetched reviews.
        crate::cache::reviews::store(
            Some(dir.path()),
            repo.path(),
            12,
            &[review_fixture(80, ReviewState::Approved, "Looks good.")],
        );
        // The open's cache read stands them up at once.
        screen.update(cx, |screen, cx| {
            screen.load_cached_reviews(Some(dir.path()), cx);
        });
        let verdict = cx.update(|_window, cx| {
            screen
                .read(cx)
                .pr_reviews
                .as_ref()
                .and_then(|reviews| rediff_core::github::review_verdict(reviews))
        });
        assert_eq!(
            verdict,
            Some(rediff_core::github::PullRequestVerdict::Approved),
            "the cached reviews stand at the open — the header's badge reads them"
        );
        // The session's fetch lands with a fresher answer — and the
        // cache no longer replaces it: a standing answer outranks it.
        screen.update(cx, |screen, cx| {
            screen.note_reviews_landed(
                vec![review_fixture(81, ReviewState::ChangesRequested, "Fix it.")],
                cx,
            );
            screen.load_cached_reviews(Some(dir.path()), cx);
        });
        let verdict = cx.update(|_window, cx| {
            screen
                .read(cx)
                .pr_reviews
                .as_ref()
                .and_then(|reviews| rediff_core::github::review_verdict(reviews))
        });
        assert_eq!(
            verdict,
            Some(rediff_core::github::PullRequestVerdict::ChangesRequested),
            "the session's answer outranks the cache"
        );
    }

    /// The review page's step: the arrows and vim's `j`/`k` walk the
    /// chunks — the page stands on the diff from the open, and the
    /// step's whole walk is the chunks' list.
    #[gpui_kit::test]
    fn the_page_step_walks_the_chunks(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(20, "TWENTY");
        let (screen, cx) = review_over_target(
            cx,
            DiffMode::Unified,
            pr_target(),
            &display,
            &[first, second],
        );
        // The split stands as run; the page stands on the first chunk.
        screen.update(cx, |screen, _| screen.split_started = true);
        settle(cx);
        let before = cx.update(|_window, cx| screen.read(cx).selected_chunk);
        assert_eq!(before, 0, "the page stands on the first chunk");
        // The step walks down…
        screen.update(cx, |screen, cx| screen.navigate(true, cx));
        assert_ne!(
            cx.update(|_window, cx| screen.read(cx).selected_chunk),
            before,
            "the step walks the chunks down"
        );
        // …and back up.
        screen.update(cx, |screen, cx| screen.navigate(false, cx));
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).selected_chunk),
            before,
            "the step walks back up"
        );
    }

    /// The pull-request section's controls: the review comment box, the
    /// Approve and Request changes buttons, and the draft count —
    /// drawn once the section opens, waiting behind the toggle while it
    /// stands closed. The constructor builds the review comment box
    /// through the window handle; the test's window is not registered
    /// yet at construction, so the fixture installs the box the same
    /// way the constructor would — over a real window.
    #[gpui_kit::test]
    fn the_pull_request_section_draws_its_verdict_controls(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        // The page stands over the diff — the split has run.
        screen.update(cx, |screen, _| {
            screen.split_started = true;
        });
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| {
                screen.review_body = Some(cx.new(|cx| {
                    gpui_kit::component::input::TextareaState::new(window, cx)
                        .placeholder("Comment on the review…")
                }));
            });
        });
        settle(cx);
        // Closed by default: the controls wait behind the toggle.
        assert!(
            cx.debug_bounds("pr-approve").is_none(),
            "the verdict controls wait behind the closed section"
        );
        screen.update(cx, |screen, cx| {
            screen.pr_open = true;
            cx.notify();
        });
        settle(cx);
        // Both verdict buttons draw — and both stand where the eye can
        // reach: each button's bounds fit inside the sidebar's, and the
        // two do not overlap. A bounds check alone would not catch a
        // button laid out past the sidebar's edge under the diff pane.
        let approve = cx
            .debug_bounds("pr-approve")
            .expect("the Approve button draws in the open section");
        let reject = cx
            .debug_bounds("pr-request-changes")
            .expect("the Request changes button draws in the open section");
        let sidebar = cx
            .debug_bounds("review-sidebar")
            .expect("the sidebar draws");
        let sidebar_right = sidebar.origin.x + sidebar.size.width;
        assert!(
            approve.origin.x + approve.size.width <= sidebar_right,
            "the Approve button stays inside the sidebar: {approve:?} vs {sidebar:?}"
        );
        assert!(
            reject.origin.x + reject.size.width <= sidebar_right,
            "the Request changes button stays inside the sidebar: {reject:?} vs {sidebar:?}"
        );
        assert!(
            approve.origin.x + approve.size.width <= reject.origin.x,
            "the two buttons stand side by side, not over one another: \
             approve {approve:?}, reject {reject:?}"
        );
        // The review comment box rides with them.
        let has_body = cx.update(|_window, cx| screen.read(cx).review_body.is_some());
        assert!(
            has_body,
            "a pull-request review carries the review comment box"
        );
    }

    /// The picker's own path end to end: a real click dispatch builds
    /// the review — inside it. The click's dispatch holds the window
    /// for its whole run, so whether the review box stands after the
    /// click is whether a constructor's window update can land during
    /// one. It must: the verdict carries its comment in that box.
    #[gpui_kit::test]
    fn a_click_built_review_carries_its_review_box(cx: &mut gpui_kit::TestAppContext) {
        use std::{cell::RefCell, rc::Rc};

        cx.update(gpui_kit::init);
        // The built review, held where the click left it.
        let holder = Rc::new(RefCell::new(None::<Entity<ReviewScreen>>));
        let holder_click = holder.clone();
        let (_root, cx) = cx.add_window_view(move |_window, _cx| ClickToReview {
            holder: holder_click,
        });

        let button = cx
            .debug_bounds("click-to-review")
            .expect("the button draws");
        cx.simulate_click(button.center(), gpui_kit::Modifiers::default());
        settle(cx);

        let has_body = cx.update(|_window, cx| {
            holder
                .borrow()
                .as_ref()
                .is_some_and(|review| review.read(cx).review_body.is_some())
        });
        assert!(
            has_body,
            "the review box stands — a review built inside a click dispatch carries it"
        );
    }

    /// A branch review carries no review comment box — there is no
    /// GitHub review to carry one for.
    #[gpui_kit::test]
    fn a_branch_review_carries_no_review_comment_box(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        let has_body = cx.update(|_window, cx| screen.read(cx).review_body.is_some());
        assert!(
            !has_body,
            "the working-tree review carries no review comment box"
        );
    }

    /// The comments section's heading carries the copy control alone —
    /// on a pull-request review included: publishing rides the review
    /// itself, so there is no sync control of its own anymore.
    #[gpui_kit::test]
    fn the_comments_strip_heads_with_the_copy_control_alone(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        // The pull-request review: the comments section opens over the
        // diff.
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        screen.update(cx, |screen, cx| {
            // The page stands over the diff — the split has run.
            screen.split_started = true;
            screen.comments_open = true;
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("copy-comments").is_some(),
            "the copy control heads the open section"
        );
        assert!(
            cx.debug_bounds("sync-comments").is_none(),
            "the sync control is gone — publishing rides the review"
        );
    }

    /// Every comment row carries its own copy control: the comment —
    /// position and text alike — to the clipboard, the row's jump
    /// notwithstanding.
    #[gpui_kit::test]
    fn every_comment_row_carries_a_copy_control(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
            screen.comments_open = true;
            cx.notify();
        });
        settle(cx);
        let row = "comment-row-comment-f.txt-modified-10-10";
        assert!(cx.debug_bounds(row).is_some(), "the row draws");
        // The copy control stands on the row's author line.
        assert!(
            cx.debug_bounds("copy-comment").is_some(),
            "the row carries its copy control"
        );
    }

    /// The copy control's click stays out of the row's: pressing the
    /// button copies the comment — position and text alike — and the
    /// row beneath it does not jump. The button's press stops its
    /// propagation, so the row's click never sees it: the selection
    /// stands where it was and no card flashes.
    #[gpui_kit::test]
    fn the_copy_control_copies_without_jumping_the_row(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let chunks = [file_chunk("a.txt", "NEW_A"), file_chunk("b.txt", "NEW_B")];
        let display = chunk_display::fixtures::display_patch();
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &chunks);
        screen.update(cx, |screen, cx| {
            // The comment sits on the second patch's line; the reviewer
            // stands on the first — a row click would travel across.
            screen.save_comment("b.txt".to_owned(), DiffSide::Modified, 2, 2, "look", cx);
            screen.comments_open = true;
            cx.notify();
        });
        settle(cx);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).selected_chunk),
            0,
            "the reviewer stands on the first chunk"
        );

        // The real click on the row's copy control.
        let button = cx
            .debug_bounds("copy-comment")
            .expect("the copy control draws");
        cx.simulate_click(button.center(), gpui_kit::Modifiers::default());
        settle(cx);

        // The comment landed on the clipboard — its position over its
        // text, the copy-all control's own shape (the blank line is the
        // separator the copy-all control writes between comments).
        let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            clipboard.as_deref(),
            Some("b.txt:2 (modified)\nlook\n\n"),
            "the copy control copied the comment"
        );
        // The row did not jump: the selection stands, no card flashed.
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).selected_chunk),
            0,
            "the row's jump never saw the copy button's press"
        );
        assert!(
            cx.update(|_window, cx| screen.read(cx).comment_flash.is_none()),
            "no card flashed — the jump never ran"
        );
    }

    /// A comment is stamped with the reviewer's face at write time: the
    /// session's identity names the author, and its avatar rides along.
    /// The stamp stands on the comment — a later identity change never
    /// rewrites it.
    #[gpui_kit::test]
    fn comments_are_stamped_with_the_reviewers_face(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        screen.update(cx, |screen, _| {
            screen.reviewer = Reviewer {
                name: Some("Serhiy S.".to_owned()),
                email: Some("serhiy@example.com".to_owned()),
                login: Some("s3rius".to_owned()),
                avatar_url: Some("https://avatars.githubusercontent.com/u/1?v=4".to_owned()),
            };
        });
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
        });
        let comment = cx.update(|_window, cx| screen.read(cx).comments[0].clone());
        assert_eq!(comment.author, "Serhiy S.", "the git name leads");
        assert_eq!(
            comment.avatar_url.as_deref(),
            Some("https://avatars.githubusercontent.com/u/1?v=4"),
            "the account avatar rides along"
        );
    }

    /// The publish's raw material: every comment in the store, as the
    /// API's inline review comments — each anchored at its range's last
    /// line on its side. Every comment the store carries is a draft:
    /// GitHub carries none of them until the publish lands.
    #[gpui_kit::test]
    fn the_publish_carries_the_drafts(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                12,
                "check this",
                cx,
            );
            screen.save_comment(
                "g.txt".to_owned(),
                DiffSide::Original,
                3,
                3,
                "use the client",
                cx,
            );
        });
        let (ids, comments) = cx.update(|_window, cx| {
            let screen = screen.read(cx);
            (screen.draft_comment_ids(), screen.review_comments())
        });
        assert_eq!(ids.len(), 2, "both drafts ride");
        assert_eq!(comments.len(), 2);
        // The first: the modified side, anchored at the range's last line.
        assert_eq!(comments[0].path, "f.txt");
        assert_eq!(comments[0].side, ReviewCommentSide::Modified);
        assert_eq!(comments[0].line, 12);
        assert_eq!(comments[0].body, "check this");
        // The second: the original side, its single line.
        assert_eq!(comments[1].side, ReviewCommentSide::Original);
        assert_eq!(comments[1].line, 3);
    }

    /// The publish removes exactly the comments it carried: a comment
    /// written while the publish was in flight stands — the next
    /// publish carries it. GitHub carries the landed ones now: the
    /// refetch that follows the publish stands them up as threads.
    #[gpui_kit::test]
    fn the_publish_removes_exactly_its_own_comments(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
        });
        // The identities the publish would carry — dispatched with it.
        let ids = cx.update(|_window, cx| screen.read(cx).draft_comment_ids());
        assert_eq!(ids.len(), 1);
        // A comment written mid-flight: it is not one of them.
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "h.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "mid-flight",
                cx,
            );
        });
        // The publish's answer lands: the dispatched comment leaves the
        // store — GitHub carries it now — and the mid-flight one stands.
        screen.update(cx, |screen, cx| {
            screen.remove_published(&ids, cx);
        });
        let paths = cx.update(|_window, cx| {
            screen
                .read(cx)
                .comments
                .iter()
                .map(|c| c.path.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            paths,
            vec!["h.txt".to_owned()],
            "the dispatched comment left the store; the mid-flight one is not swept along"
        );
    }

    /// Deleting a draft comment: every comment the store carries is a
    /// draft — GitHub carries none of them until a publish lands — so
    /// the store simply loses it. There is nothing on GitHub for it to
    /// take with it.
    #[gpui_kit::test]
    fn deleting_a_draft_comment_loses_it(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
            screen.save_comment(
                "g.txt".to_owned(),
                DiffSide::Original,
                3,
                3,
                "use the client",
                cx,
            );
        });
        // The reviewer deletes both drafts.
        screen.update(cx, |screen, cx| {
            screen.save_comment("f.txt".to_owned(), DiffSide::Modified, 10, 10, "", cx);
            screen.save_comment("g.txt".to_owned(), DiffSide::Original, 3, 3, "", cx);
        });
        let comments = cx.update(|_window, cx| screen.read(cx).comments.len());
        assert_eq!(comments, 0, "both drafts left the store");
    }

    /// The publish dispatches for real: the job rides the worker, the
    /// answer lands, and the screen stands back down. A repository with
    /// no origin fails the publish before any network — and the draft
    /// stands for the next try.
    #[gpui_kit::test]
    fn the_publish_dispatches_and_stands_back_down(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        // A repository with no origin: the publish fails before any
        // network — the git read alone refuses it.
        let repo = crate::testutil::repo_with_branches();
        screen.update(cx, |screen, _| {
            screen.repo_root = repo.path().to_path_buf();
        });
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
        });
        // The worker is a real thread: its answer's wake allowed, as
        // the peek tests stand it.
        cx.cx.dispatcher.allow_parking();
        screen.update(cx, |screen, cx| {
            screen.submit_review(ReviewEvent::Approve, cx);
        });
        // The publish stands under way: the buttons stand down.
        assert!(
            cx.update(|_window, cx| screen.read(cx).publishing),
            "the buttons stand down while the publish runs"
        );
        // The worker's failure lands: the screen stands back up.
        wait_for(cx, |cx| {
            !cx.update(|_window, cx| screen.read(cx).publishing)
        });
        let drafts = cx.update(|_window, cx| screen.read(cx).comments.len());
        assert_eq!(
            drafts, 1,
            "the failure left the draft standing for the next try"
        );
    }

    // The review threads' rendering: the cards at their anchor lines,
    // the resolved strips and their expand, the displaced pins with
    // their reason tags, and the reply composer's optimistic stand.

    /// A thread comment for the rendering tests: the database ID and
    /// the anchor line — `None` for a file-level thread's.
    fn thread_comment_fixture(database_id: u64, line: Option<u32>) -> ThreadComment {
        ThreadComment {
            database_id,
            node_id: format!("COMMENT_{database_id}"),
            author: format!("reviewer_{database_id}"),
            avatar_url: None,
            body: "check this".to_owned(),
            created_at: "2026-12-24T10:00:00Z".to_owned(),
            path: "f.txt".to_owned(),
            line,
            side: ReviewCommentSide::Modified,
            reply_to: None,
        }
    }

    /// A review thread over the given comments, resolved or not.
    fn thread_fixture(comments: Vec<ThreadComment>, resolved: bool) -> ReviewThread {
        ReviewThread {
            node_id: "THREAD_1".to_owned(),
            resolved,
            comments,
        }
    }

    /// The thread card renders at its anchor line: the root comment's
    /// card stands beneath the line the thread rides.
    #[gpui_kit::test]
    fn the_thread_card_renders_at_its_anchor_line(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        screen.update(cx, |screen, cx| {
            screen.review_threads = Some(vec![thread_fixture(
                vec![thread_comment_fixture(10, Some(10))],
                false,
            )]);
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("thread-card-THREAD_1").is_some(),
            "the card renders beneath its line"
        );
        assert!(
            cx.debug_bounds("thread-comment-10").is_some(),
            "the root comment's card stands in it"
        );
    }

    /// A resolved thread stands collapsed by nature: the strip names
    /// the comments it carries, and the strip's click expands the
    /// thread into its full card.
    #[gpui_kit::test]
    fn the_resolved_thread_stands_as_its_strip(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        screen.update(cx, |screen, cx| {
            screen.review_threads = Some(vec![thread_fixture(
                vec![
                    thread_comment_fixture(10, Some(10)),
                    thread_comment_fixture(11, Some(10)),
                ],
                true,
            )]);
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("thread-strip-THREAD_1").is_some(),
            "the resolved thread stands as its strip"
        );
        assert!(
            cx.debug_bounds("thread-card-THREAD_1").is_none(),
            "the card does not stand while the strip does"
        );
        // The strip's click expands the thread.
        let strip = cx
            .debug_bounds("thread-strip-THREAD_1")
            .expect("the strip draws");
        cx.simulate_click(strip.center(), gpui_kit::Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("thread-card-THREAD_1").is_some(),
            "the click expands the thread into its card"
        );
        assert!(
            cx.debug_bounds("thread-strip-THREAD_1").is_none(),
            "the strip leaves with the expansion"
        );
    }

    /// The header arrow folds the thread box down to its line, and the
    /// arrow's click stands the comments back up — the fold rides the
    /// reviewer's reading of the diff.
    #[gpui_kit::test]
    fn the_header_arrow_folds_the_thread_box(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        screen.update(cx, |screen, cx| {
            screen.review_threads = Some(vec![thread_fixture(
                vec![
                    thread_comment_fixture(10, Some(10)),
                    thread_comment_fixture(11, Some(10)),
                ],
                false,
            )]);
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("thread-comment-10").is_some(),
            "the thread stands whole before the fold"
        );
        // The header's click folds the box down to its line.
        let header = cx
            .debug_bounds("thread-fold-header-THREAD_1")
            .expect("the header draws");
        cx.simulate_click(header.center(), gpui_kit::Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("thread-comment-10").is_none(),
            "the comments leave with the fold"
        );
        assert!(
            cx.debug_bounds("thread-box-THREAD_1").is_some(),
            "the box stands closed down to its header"
        );
        // The header's click stands them back up.
        let header = cx
            .debug_bounds("thread-fold-header-THREAD_1")
            .expect("the header draws");
        cx.simulate_click(header.center(), gpui_kit::Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("thread-comment-10").is_some(),
            "the header's click stands the comments back up"
        );
    }

    /// The `<details>` block stands in a comment body folded as GitHub
    /// folds it: the box at its summary, the hidden content away, and
    /// the header's click flipping the fold both ways.
    #[gpui_kit::test]
    fn the_details_block_folds_under_its_summary(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        let mut comment = thread_comment_fixture(10, Some(10));
        comment.body =
            "<details>\n<summary>Click to expand</summary>\n\nHidden content.\n\n</details>"
                .to_owned();
        screen.update(cx, |screen, cx| {
            screen.review_threads = Some(vec![thread_fixture(vec![comment], false)]);
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("details-box-thread-comment-10/0").is_some(),
            "the box stands at its summary"
        );
        assert!(
            cx.debug_bounds("details-content-thread-comment-10/0")
                .is_none(),
            "the hidden content stands folded"
        );
        // The header's click unfolds the block.
        let header = cx
            .debug_bounds("details-header-thread-comment-10/0")
            .expect("the header draws");
        cx.simulate_click(header.center(), gpui_kit::Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("details-content-thread-comment-10/0")
                .is_some(),
            "the header's click unfolds the block"
        );
        // The header's click folds it back.
        let header = cx
            .debug_bounds("details-header-thread-comment-10/0")
            .expect("the header draws");
        cx.simulate_click(header.center(), gpui_kit::Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("details-content-thread-comment-10/0")
                .is_none(),
            "the header's click folds the block back"
        );
    }

    /// The `open` attribute stands the block open to begin with — and
    /// the header's click still folds it.
    #[gpui_kit::test]
    fn an_open_details_block_stands_open(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        let mut comment = thread_comment_fixture(10, Some(10));
        comment.body =
            "<details open>\n<summary>Shown</summary>\n\nVisible content.\n\n</details>".to_owned();
        screen.update(cx, |screen, cx| {
            screen.review_threads = Some(vec![thread_fixture(vec![comment], false)]);
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("details-content-thread-comment-10/0")
                .is_some(),
            "the attribute stands the block open"
        );
        let header = cx
            .debug_bounds("details-header-thread-comment-10/0")
            .expect("the header draws");
        cx.simulate_click(header.center(), gpui_kit::Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("details-content-thread-comment-10/0")
                .is_none(),
            "the header's click folds the open block"
        );
    }

    /// A displaced thread pins inside its file's block: the anchor line
    /// stands beyond the installed chunk's hunk, so the card rides the
    /// nearest rendered line, carrying its remembered anchor and its
    /// reason's tag. The chunk carries git's own three lines of context
    /// — the shape rediff's split produces (`SPLIT_CONTEXT = 3`): the
    /// view's folded context carries the hunk whole, so every line of
    /// it renders and the pin has a line to ride.
    #[gpui_kit::test]
    fn the_displaced_thread_pins_with_its_reason(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        // Three lines of context around the change at line 10: the hunk
        // carries lines 7 through 13, all of them rendered.
        let chunk = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n\
                     @@ -7,7 +7,7 @@\n line 7\n line 8\n line 9\n-line 10\n\
                     +TEN\n line 11\n line 12\n line 13\n"
            .to_owned();
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[chunk]);
        screen.update(cx, |screen, cx| {
            // Line 50 stands beyond the chunk's hunk — no chunk of the
            // split carries it: the pin's reason is the re-split that
            // moved it.
            screen.review_threads = Some(vec![thread_fixture(
                vec![thread_comment_fixture(50, Some(50))],
                false,
            )]);
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("thread-card-THREAD_1").is_some(),
            "the displaced thread stands pinned"
        );
        assert!(
            cx.debug_bounds("thread-pin-THREAD_1").is_some(),
            "the pin carries its remembered anchor and reason tag"
        );
    }

    /// A file-level thread — no anchor line — pins at the file block's
    /// top, carrying its file-level tag.
    #[gpui_kit::test]
    fn the_file_level_thread_pins_at_its_file_block_top(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        screen.update(cx, |screen, cx| {
            screen.review_threads = Some(vec![thread_fixture(
                vec![thread_comment_fixture(10, None)],
                false,
            )]);
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("thread-card-THREAD_1").is_some(),
            "the file-level thread stands at its file block's top"
        );
        assert!(
            cx.debug_bounds("thread-pin-THREAD_1").is_some(),
            "the pin carries its file-level tag"
        );
    }

    /// The optimistic reply's card stands beneath the comment it
    /// answers — muted while the post is still in flight.
    #[gpui_kit::test]
    fn the_optimistic_reply_stands_beneath_its_comment(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        screen.update(cx, |screen, cx| {
            screen.review_threads = Some(vec![thread_fixture(
                vec![thread_comment_fixture(10, Some(10))],
                false,
            )]);
            screen
                .optimistic_replies
                .push(super::threads::OptimisticReply {
                    seq: 1,
                    parent_database_id: 10,
                    body: "Looks good to me.".to_owned(),
                    posted: false,
                    comment_id: None,
                });
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("optimistic-reply").is_some(),
            "the optimistic card stands beneath the comment it answers"
        );
    }

    /// The reply composer's flow: the Reply control opens the composer
    /// beneath the comment, the typed text posts immediately — the
    /// composer closes and the optimistic card stands in its place. The
    /// worker's answer is not awaited: the test reads the state the post
    /// stood up, not the API's eventual word.
    #[gpui_kit::test]
    fn the_reply_composer_posts_an_optimistic_reply(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        // This test reads the optimistic stand the post stands up: the
        // worker's answer — fast-failing without a sign-in, as on CI —
        // must not revert it before the read, so the inbox is drained
        // but never answered.
        screen.update(cx, |screen, _| screen.worker = worker::spawn_silent());
        screen.update(cx, |screen, cx| {
            screen.review_threads = Some(vec![thread_fixture(
                vec![thread_comment_fixture(10, Some(10))],
                false,
            )]);
            cx.notify();
        });
        settle(cx);
        // The Reply control opens the composer beneath the comment.
        let reply_button = cx
            .debug_bounds("thread-reply-10")
            .expect("the reply control draws");
        cx.simulate_click(reply_button.center(), gpui_kit::Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("reply-composer").is_some(),
            "the composer opens beneath the comment it answers"
        );
        // Real typing lands in the box, and the post key stands the
        // reply up: the composer closes, the optimistic card stands.
        cx.simulate_input("Looks good to me.");
        cx.simulate_keystrokes("ctrl-enter");
        let (draft_gone, posted) = cx.update(|_window, cx| {
            let screen = screen.read(cx);
            (
                screen.reply_draft.is_none(),
                screen
                    .optimistic_replies
                    .iter()
                    .map(|reply| (reply.parent_database_id, reply.posted, reply.body.clone()))
                    .collect::<Vec<_>>(),
            )
        });
        assert!(draft_gone, "the composer closed after the post");
        assert_eq!(
            posted,
            vec![(10, false, "Looks good to me.".to_owned())],
            "the reply stands optimistic beneath the comment it answers"
        );
    }

    /// The reply's post with the worker gone at the door: the composer
    /// closes either way, but the optimistic card never stands — the
    /// send's failure takes the stand back down at once, the toast
    /// carrying the trouble. [`worker::spawn_silent`]'s test reads the
    /// stand held pending; this reads the failure path's unwinding.
    #[gpui_kit::test]
    fn the_reply_post_with_a_gone_worker_takes_the_stand_back_down(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        // The worker is gone before the job rides: every send fails
        // at the door.
        screen.update(cx, |screen, _| screen.worker = worker::spawn_dead());
        screen.update(cx, |screen, cx| {
            screen.review_threads = Some(vec![thread_fixture(
                vec![thread_comment_fixture(10, Some(10))],
                false,
            )]);
            cx.notify();
        });
        settle(cx);
        // The Reply control opens the composer beneath the comment.
        let reply_button = cx
            .debug_bounds("thread-reply-10")
            .expect("the reply control draws");
        cx.simulate_click(reply_button.center(), gpui_kit::Modifiers::default());
        settle(cx);
        // The post key stands the reply up — and the gone worker's door
        // takes it back down before the test reads.
        cx.simulate_input("Looks good to me.");
        cx.simulate_keystrokes("ctrl-enter");
        let (draft_gone, stands) = cx.update(|_window, cx| {
            let screen = screen.read(cx);
            (
                screen.reply_draft.is_none(),
                screen
                    .optimistic_replies
                    .iter()
                    .map(|reply| reply.parent_database_id)
                    .collect::<Vec<_>>(),
            )
        });
        assert!(draft_gone, "the composer closed after the post");
        assert!(
            stands.is_empty(),
            "the gone worker's door takes the optimistic stand back down: {stands:?}"
        );
    }

    /// The reviewer's own comment carries the edit and the withdrawal —
    /// GitHub's controls on their own words — while another's carries
    /// neither; the reply stands on every comment alike.
    #[gpui_kit::test]
    fn the_own_comment_carries_the_edit_and_the_delete(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        screen.update(cx, |screen, cx| {
            screen.reviewer.login = Some("reviewer_10".to_owned());
            screen.review_threads = Some(vec![thread_fixture(
                vec![
                    thread_comment_fixture(10, Some(10)),
                    thread_comment_fixture(11, Some(10)),
                ],
                false,
            )]);
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("thread-edit-10").is_some(),
            "the reviewer's own comment carries the edit"
        );
        assert!(
            cx.debug_bounds("thread-delete-10").is_some(),
            "the reviewer's own comment carries the withdrawal"
        );
        assert!(
            cx.debug_bounds("thread-edit-11").is_none(),
            "another's comment carries no edit"
        );
        assert!(
            cx.debug_bounds("thread-delete-11").is_none(),
            "another's comment carries no withdrawal"
        );
        assert!(
            cx.debug_bounds("thread-reply-10").is_some()
                && cx.debug_bounds("thread-reply-11").is_some(),
            "the reply stands on every comment alike"
        );
    }

    /// The delete click withdraws the comment: the card leaves the
    /// threads at once and the in-flight stand keeps the poll's landing
    /// from standing it back out. The worker's answer is not awaited:
    /// the test reads the removal the click stood up.
    #[gpui_kit::test]
    fn the_delete_click_withdraws_the_comment(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        // This test reads the withdrawal and the in-flight stand the click
        // stands up: the worker's answer — fast-failing without a sign-in,
        // as on CI — must not lift either before the read, so the inbox is
        // drained but never answered.
        screen.update(cx, |screen, _| screen.worker = worker::spawn_silent());
        screen.update(cx, |screen, cx| {
            screen.reviewer.login = Some("reviewer_10".to_owned());
            screen.review_threads = Some(vec![thread_fixture(
                vec![thread_comment_fixture(10, Some(10))],
                false,
            )]);
            cx.notify();
        });
        settle(cx);
        let delete = cx
            .debug_bounds("thread-delete-10")
            .expect("the withdrawal control draws");
        cx.simulate_click(delete.center(), gpui_kit::Modifiers::default());
        let (gone, pending) = cx.update(|_window, cx| {
            let screen = screen.read(cx);
            (
                screen.review_threads.as_ref().is_none_or(|threads| {
                    threads.iter().all(|thread| {
                        thread
                            .comments
                            .iter()
                            .all(|comment| comment.database_id != 10)
                    })
                }),
                screen.pending_deletes.contains(&10),
            )
        });
        assert!(gone, "the comment leaves the threads at once");
        assert!(
            pending,
            "the in-flight stand stands over the poll's landing"
        );
        // The card leaves the view with it.
        settle(cx);
        assert!(
            cx.debug_bounds("thread-comment-10").is_none(),
            "the card leaves the view"
        );
    }

    /// The edit flow: the Edit control opens the composer beneath the
    /// comment carrying its current text, and Save stands the new body
    /// over it at once. The worker's answer is not awaited: the test
    /// reads the edit the save stood up.
    #[gpui_kit::test]
    fn the_edit_composer_rewrites_the_comment(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        // This test reads the rewritten body the save stands up: the
        // worker's answer — fast-failing without a sign-in, as on CI —
        // must not restore the old body before the read, so the inbox is
        // drained but never answered.
        screen.update(cx, |screen, _| screen.worker = worker::spawn_silent());
        screen.update(cx, |screen, cx| {
            screen.reviewer.login = Some("reviewer_10".to_owned());
            screen.review_threads = Some(vec![thread_fixture(
                vec![thread_comment_fixture(10, Some(10))],
                false,
            )]);
            cx.notify();
        });
        settle(cx);
        // The Edit control opens the composer beneath the comment.
        let edit = cx
            .debug_bounds("thread-edit-10")
            .expect("the edit control draws");
        cx.simulate_click(edit.center(), gpui_kit::Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("edit-composer").is_some(),
            "the composer opens beneath the comment"
        );
        // The box carries the comment's current text.
        let prefill = cx.update(|_window, cx| {
            screen
                .read(cx)
                .edit_draft
                .as_ref()
                .map(|draft| draft.input.read(cx).value().to_string())
        });
        assert_eq!(
            prefill.as_deref(),
            Some("check this"),
            "the box carries the comment's current text"
        );
        // The rewritten text saves: the new body stands over the
        // comment at once, the composer closing with it.
        let input = cx
            .update(|_window, cx| {
                screen
                    .read(cx)
                    .edit_draft
                    .as_ref()
                    .map(|draft| draft.input.clone())
            })
            .expect("the composer stands");
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.set_value("rewritten", window, cx);
            });
        });
        let save = cx
            .debug_bounds("edit-save")
            .expect("the save control draws");
        cx.simulate_click(save.center(), gpui_kit::Modifiers::default());
        let (draft_gone, body) = cx.update(|_window, cx| {
            let screen = screen.read(cx);
            (
                screen.edit_draft.is_none(),
                screen.review_threads.as_ref().and_then(|threads| {
                    threads.first().and_then(|thread| {
                        thread.comments.first().map(|comment| comment.body.clone())
                    })
                }),
            )
        });
        assert!(draft_gone, "the composer closed after the save");
        assert_eq!(
            body.as_deref(),
            Some("rewritten"),
            "the new body stands over the comment"
        );
    }
}
