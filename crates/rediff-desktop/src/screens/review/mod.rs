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
//! (reviews, patches, files, comments) over the copy control and the
//! re-generate footer, plus the sections a pull-request review carries
//! alone at the bottom: the review controls, the request's merge and
//! close after them, and the view settings as the last section. Every
//! review — pull request included — stands
//! on the diff from its open: the pull request's description rides the
//! open's fetch and the header's Overview button opens it as a sheet,
//! and its reviews ride it for the header's verdict badge and the
//! sidebar's list. The sidebar rides beside the diff in the flex row: it never
//! overlays the diff, and each section stays open until its own button
//! closes it. Comments belong to this review alone — the target's file
//! on disk — and carry the lines' content they were written against,
//! so a split that moves the content marks them outdated.
//!
//! The screen is big, so it is split by concern:
//!
//! - [`session`] — the session's standing state — the dispatch's
//!   identity and the page's working state — and the worker dispatch,
//!   the progress drain, the repo watcher's loop, regenerate/resplit,
//!   and the diff-mode policy;
//! - [`repo_watch`] — the outdated banner's state: the baselines the
//!   split ran on and the verdict the watcher's tick weighs them
//!   against;
//! - [`chunks`] — the diff & chunks group's standing state (the
//!   installed diff, the chunk stack and selection, the marks, the
//!   detail cards, the chunk query, the topbar search, the find bar),
//!   chunk and file selection, the Tests filter, the sidebar lists,
//!   reveal/copy/detail toggles;
//! - [`find`] — the diff viewer's find bar: the query over the installed
//!   diff's lines, its matches and their highlights;
//! - [`comments`] — the reviewer's comments: the store, its persistence,
//!   the outdated judgement, and the inline composer;
//! - [`discussion`] — the pull request's own page: the fetch from
//!   GitHub, the Overview sheet's answer, and the watcher's refresh —
//!   beside the text helpers the page's Markdown bodies share;
//! - [`reviews`] — the pull request's submitted reviews: their fetch,
//!   the standing answers, and the verdict the header's badge reads;
//! - [`review_sheet`] — the review sheet: the left-side drawer a
//!   sidebar review row opens, carrying the review's message, its
//!   comments over their replies, the jump arrows, and the reply
//!   composer;
//! - [`threads`] — the pull request's review threads: the poll that
//!   keeps them current, the toasts their landings raise, and the
//!   replies and resolves the threads answer with;
//! - [`checks`] — the Checks section: the head's check runs and the
//!   fetches that keep them current, the approval in flight, the
//!   display-state mapping the rows and badges ride, and the sorting
//!   and time formatters they read;
//! - [`check_sheet`] — the checks sheet: the right-side drawer a
//!   completed Actions row opens, carrying the workflow run's jobs
//!   and the completed ones' logs;
//! - [`overview_sheet`] — the overview sheet: the left-side drawer the
//!   header's Overview button opens, carrying the request's two ends,
//!   its description, and the conversation comments;
//! - [`sheet`] — the sheet module: the stand the review's four sheets
//!   ride — peek, review, checks, and overview — the single top's
//!   close, the builder scaffold, and the view-entity liveness
//!   discipline;
//! - [`github`] — publishing the review's comments to GitHub: the
//!   approve/reject review carrying every comment in the store as its
//!   inline comments, and the request's merge and close;
//! - [`peek`] — the peek sheets: Ctrl/Cmd+click on a symbol resolves it
//!   through the language servers and slides the answer in from the
//!   right, sheet stacking as the reviewer travels deeper;
//! - [`peek_hover`] — the peek & hover group: the stacked sheets and
//!   the hover gesture's stands;
//! - [`hover`] — the hover docs card: Ctrl/Cmd+hover over a symbol asks
//!   the language servers for its docs, and the root raises a card
//!   beside the mouse with them;
//! - [`sidebar`] — the sidebar's standing state: the fold, the width
//!   the reviewer dragged it to, the sections' own toggles, the files
//!   highlight, and the reviews list;
//! - [`view`] — the elements: header, banner, sidebar, panes, diff
//!   annotations, and the sidebar's row builders.

mod check_sheet;
mod checks;
mod chunks;
mod comment_controls;
mod comment_input;
mod comments;
mod details;
mod discussion;
mod feedback;
mod find;
mod github;
mod hover;
mod menu;
mod overview_sheet;
mod peek;
mod peek_hover;
mod repo_watch;
mod review_sheet;
mod reviews;
mod session;
mod sheet;
mod sidebar;
mod threads;
mod view;

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, Focusable as _, IntoElement, Render,
    Subscription, WeakEntity, Window,
    base::{NavMotion, NavStackState},
    component::{
        diff::{DiffFile, DiffMode, DiffState},
        input::{InputEvent, InputState},
    },
};

use crate::{
    app::RediffApp,
    comments::Reviewer,
    settings::DiffModePref,
    watcher::{self, Watcher},
    worker::{ReviewTarget, WorkerHandle},
};
// The root's trip-home test stands a dispatch through the review's
// crate-visible door: the token type rides the test build alone.
#[cfg(test)]
use crate::worker::CancelToken;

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

use checks::Checks;
use chunks::DiffView;
use comment_input::CommentInput;
use feedback::FeedbackStore;
use github::PrAction;
use peek_hover::PeekHover;
use repo_watch::RepoWatch;
use session::Session;
use sidebar::Sidebar;
use view::render;

/// One collapsible section of the review screen's left sidebar: the
/// patches list, the current chunk's files, the review's comments, the
/// diff viewer's view settings, or — on a pull-request review — the
/// review controls and the request's merge and close. Each section has
/// its own toggle — opening one never closes another, and none of them
/// overlays the diff.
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
    /// The review section: the verdict buttons and the review comment.
    /// Only a pull-request review carries it.
    Review,
    /// The pull-request section: the request's merge and close — its
    /// two ends — standing after the review section. Only a
    /// pull-request review carries it.
    PullRequest,
    /// The diff viewer's view settings — the sidebar's last section.
    View,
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

/// The Review screen's state: the groups own their flags — the
/// session's dispatch state, the repo watch's banner, the sidebar's
/// toggles, the feedback store — none of them bundles into a single
/// mode.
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
    /// The app's PR watcher's news, subscribed at birth: the page on
    /// top reacts to the request it reviews. Kept alive for the
    /// screen's lifetime — dropping the subscription detaches the
    /// wiring. `None` in a harness without a watcher.
    ///
    /// Write-only by design: nothing reads the handle back, the field
    /// exists purely for the subscription's `Drop` side effect.
    #[expect(dead_code)]
    watch_sub: Option<Subscription>,
    /// The session's standing state: the dispatch's identity and the
    /// page's working state — the spinner, the failure and block panes,
    /// the in-flight fetches and the stage. See [`Session`].
    session: Session,
    /// The diff & chunks group: what the diff viewer stands on — the
    /// installed diff and its mode, the chunk stack and the selection,
    /// the marks, the detail cards, the chunk query, the topbar search,
    /// and the find bar. See [`DiffView`].
    diff_view: DiffView,

    /// The main repo root — the watcher fingerprints against it.
    repo_root: PathBuf,
    /// What this session reviews: the staged index or a branch.
    pub target: ReviewTarget,
    /// The repo watch: the baselines the split ran on and the banner's
    /// news — the outdated banner's state and the judgement that raises
    /// it. See [`RepoWatch`].
    repo_watch: RepoWatch,
    /// The feedback store: the fetched feedback (the description, the
    /// reviews, the threads), the drafts and composers, the optimistic
    /// stands, the baselines, and the comments cluster — the screens and
    /// the sheets ask it, never touch its fields. See
    /// [`FeedbackStore`].
    feedback: FeedbackStore,
    /// The comment a jump just landed on: its card flashes for a moment
    /// so the eye catches it among the diff's lines. Cleared by a timer
    /// (a newer jump supersedes it, the comparison keeping an older one
    /// from wiping the fresh flash) — the same shape as `copied_file`.
    comment_flash: Option<String>,
    /// The sidebar's standing state: the fold, the width, the sections'
    /// toggles, the files highlight, and the reviews list. See
    /// [`Sidebar`].
    sidebar: Sidebar,
    /// The Checks section's standing state: the head's check runs and
    /// the runs awaiting approval on it, and the fetches' and the
    /// approval's in-flight stands. See [`Checks`].
    checks: Checks,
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
    /// The reviewer behind the comments: the repository's git identity
    /// and the signed-in GitHub account's face, read once when the
    /// session starts. Every comment the screen writes is stamped with
    /// it.
    reviewer: Reviewer,
    /// The review comment the pull-request section collects — the body
    /// the approve/reject review carries. `None` outside a pull-request
    /// review, which has no section to collect one in — and until the
    /// deferred build lands it (see [`spawn_window_bound`](Self::spawn_window_bound)).
    review_body: Option<Entity<CommentInput>>,
    /// A GitHub publish is in flight: the approve/reject buttons stand
    /// down until the answer lands — a second click would queue a
    /// duplicate publish.
    publishing: bool,
    /// The pull request's disposition in flight: the merge or the
    /// close the pull-request section's buttons posted — one at a
    /// time, the pressed button standing the spinner while its sibling
    /// stands down. See [`PrAction`].
    pr_action: Option<PrAction>,
    /// The overview sheet's comment box — the conversation comment's
    /// text. The box stands up once at the sheet's first open and is
    /// kept across opens: a draft survives the sheet's close.
    overview_comment_input: Option<Entity<CommentInput>>,
    /// A conversation comment's post is in flight: the box's post
    /// stands down until the answer lands — a second press would queue
    /// a duplicate comment.
    posting_comment: bool,
    /// The peek & hover group: the stacked peek sheets and the hover
    /// gesture's stands. See [`PeekHover`].
    peek_hover: PeekHover,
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
        watcher: Option<Entity<Watcher>>,
        repo_root: PathBuf,
        target: ReviewTarget,
        diff_mode: DiffMode,
        reviewer: Reviewer,
        cx: &mut Context<Self>,
    ) -> Self {
        let diff_state = Self::birth_setup(cx, window_handle, &target, diff_mode);
        // The watcher's news rides the page from birth: the page on
        // top reacts to the request it reviews — the subscription
        // stands with the page, and the reaction checks the top when
        // it lands.
        let watch_sub = watcher.map(|watcher| {
            cx.subscribe(&watcher, |screen, _watcher, ev: &watcher::Event, cx| {
                screen.on_watch_event(ev, cx);
            })
        });
        Self {
            weak,
            stack,
            weak_self: None,
            window_handle,
            worker,
            watch_sub,
            repo_root,
            // The session's group: the dispatch's identity and the
            // page's working state — the spinner takes the page from
            // the first paint; the project screen dispatches the job
            // behind it.
            session: Session::default(),
            // The diff & chunks group: the installed diff rides in from
            // the birth setup, the mode from the constructor.
            diff_view: DiffView::new(diff_state, diff_mode),
            target,
            repo_watch: RepoWatch::default(),
            feedback: FeedbackStore::default(),
            comment_flash: None,
            // The sidebar's group: the fold, the width, the sections'
            // toggles, the files highlight, and the reviews list. The
            // checks stand folded from the first paint: the section's
            // header carries the head's CI standing as its per-state
            // mini-badges, folded or open — the rows open under the
            // reviewer's own click.
            sidebar: Sidebar::default(),
            // The checks' group: the head's runs and the fetches' stands.
            checks: Checks::default(),
            expanded_threads: HashSet::new(),
            folded_threads: HashSet::new(),
            details_open: HashMap::new(),
            reviewer,
            // The window-bound pieces: the deferred build stands them
            // up once the dispatch that raised this page has landed.
            review_body: None,
            publishing: false,
            pr_action: None,
            // The overview sheet's comment box stands up at the
            // sheet's first open.
            overview_comment_input: None,
            posting_comment: false,
            // The peek & hover group: the stacked sheets and the hover
            // gesture's stands.
            peek_hover: PeekHover::default(),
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
            // The review comment box's handle rides the page's, for the
            // Preview tab's details folds — cloned off `this`, which the
            // landing below still reads.
            let body_weak = this.clone();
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
                        let weak = body_weak.clone();
                        cx.new(|cx| {
                            CommentInput::new(window, cx, "Comment on the review…", Some(weak))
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
                screen.diff_view.set_search(Some(search));
                screen.diff_view.set_search_sub(Some(search_sub));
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
        let Some(search) = self.diff_view.search().cloned() else {
            return;
        };
        search.read(cx).focus_handle(cx).focus(window, cx);
    }

    /// The topbar's search input, for the root's render: typing filters
    /// this screen's chunk list. Crate-visible: the root's topbar reads
    /// it.
    pub(crate) fn search(&self) -> Option<Entity<InputState>> {
        self.diff_view.search().cloned()
    }

    /// The screen's own weak handle, set right after construction — the
    /// sidebar rows need it before the first render.
    pub fn set_weak_self(&mut self, weak: WeakEntity<Self>) {
        self.weak_self = Some(weak);
    }

    /// The header's back button: pop to the picker. The language
    /// servers keep running — the splitters and the worktree stay for
    /// the next review of this project, and a warm server answers the
    /// next diff's questions without a restart. The page underneath
    /// refreshes: the tree may have moved outside the app while this
    /// page was covered.
    pub(super) fn go_back(&mut self, cx: &mut Context<Self>) {
        // The peek sheets are the review's — they go with the page.
        self.close_peek_sheets(cx);
        // So does the hover docs card standing over the diff.
        crate::hover_card::clear(self.weak.as_ref(), cx);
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
    /// button's own pop.
    pub fn cancel_split(&mut self, cx: &mut Context<Self>) {
        if !self.session.loading() {
            return;
        }
        if let Some(cancel) = self.session.take_cancel() {
            cancel.cancel();
        }
        self.go_back(cx);
    }

    /// Whether a dispatch is on its way: the spinner takes the page.
    /// Read from outside — the Project screen's duplicate-click guard
    /// and the root's trip-home guard.
    pub const fn loading(&self) -> bool {
        self.session.loading()
    }

    /// Crate-visible: the root's trip-home test stands a dispatch in
    /// flight — the loading state `start` leaves until the worker
    /// answers. Test-only: production stands the dispatch through
    /// [`stand_dispatch`](Session::stand_dispatch) inside the review.
    #[cfg(test)]
    pub(crate) fn stand_dispatch(&mut self, cancel: CancelToken) {
        self.session.stand_dispatch(cancel);
    }

    /// Crate-visible: the root's status-bar test blocks with it — the
    /// same footing the outcome's block rides. Test-only: production
    /// stands the block through [`note_blocked`](Session::note_blocked)
    /// inside the review.
    #[cfg(test)]
    pub(crate) fn note_blocked(&mut self, message: String, base: String) {
        self.session.note_blocked(message, base);
    }
}

impl Render for ReviewScreen {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The diff style may have changed in Settings while this page was
        // covered; pick the current setting up before rendering. Dynamic
        // resolves against the files standing in the state right now.
        let pref = crate::entity::read_weak(self.weak.as_ref(), cx, |root| root.ui.diff_mode);
        if let Some(pref) = pref {
            let mode = resolve_diff_style(pref, self.diff_view.diff_state().read(cx).files());
            if self.diff_view.diff_mode() != mode {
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
    use rediff_core::{
        SplitChunk,
        config::ContextMode,
        github::{
            CheckRun, PendingWorkflowRun, PullRequestDiscussion, PullRequestReview,
            ReviewCommentSide, ReviewEvent, ReviewState, ReviewThread, ThreadComment,
        },
    };

    use crate::{
        chunk_display,
        settings::TestsFilter,
        worker::{self, CancelToken},
    };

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
                    None,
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
            screen.session.finish_dispatch();
            screen.diff_view.set_chunks(Some(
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
            ));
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
                            None,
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
                    None,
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
            screen.session.stand_dispatch(cancel.clone());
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
        let installed = cx.update(|_window, cx| screen.read(cx).diff_view.last_installed_chunk());
        assert_eq!(installed, 1, "the trip to chunk B installed");
        assert!(
            cx.debug_bounds("comment-card").is_none(),
            "the comment folds away in the chunk that does not show its line"
        );
        // And back — the comment stands again under its line.
        screen.update(cx, |screen, cx| screen.select_chunk(0, cx));
        settle(cx);
        let installed = cx.update(|_window, cx| screen.read(cx).diff_view.last_installed_chunk());
        assert_eq!(installed, 0, "the trip back installed chunk A");
        assert!(
            cx.debug_bounds("comment-card").is_some(),
            "the comment survives the round trip between chunks"
        );
    }

    /// The local card stands its comment's Markdown up through the page's
    /// one pipeline — not as plain text. A `<details>` block in a saved
    /// comment rises as the foldable box, the witness that the card rides
    /// `render_body_segments` rather than printing the raw body.
    #[gpui_kit::test]
    fn a_saved_comment_stands_its_markdown_up(cx: &mut gpui_kit::TestAppContext) {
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
                "<details>\n<summary>Click me</summary>\n\nhidden body\n\n</details>",
                cx,
            );
        });
        settle(cx);
        assert!(
            cx.debug_bounds("comment-card").is_some(),
            "the saved comment's card stands"
        );
        // The card's owner namespace keys the block apart from every
        // thread comment's: `comment-card-` over the annotation's id,
        // the block's path `0` at the top.
        let annotation_id = crate::comments::comment_id("f.txt", DiffSide::Modified, 10, 10);
        let details_box =
            Box::leak(format!("details-box-comment-card-{annotation_id}/0").into_boxed_str());
        assert!(
            cx.debug_bounds(details_box).is_some(),
            "the card stands the comment's details block up as Markdown, not plain text"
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
                .feedback
                .draft()
                .map(|draft| draft.input.read(cx).value(cx).to_string())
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
        let stored = cx.update(|_window, cx| screen.read(cx).feedback.comments().to_vec());
        assert_eq!(stored.len(), 1, "Ctrl+Enter saved the comment");
        assert_eq!(
            stored[0].text, "check this",
            "the saved text is the typed text"
        );
        assert_eq!(stored[0].start, 10);
        assert_eq!(stored[0].end, 10);
        let draft_gone = cx.update(|_window, cx| screen.read(cx).feedback.draft().is_none());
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
            screen.diff_view.set_chunk_query("chunk 1".to_owned());
            assert_eq!(screen.searchable_chunk_indices(cx), vec![1]);
            // Row 0 under the query is chunk 1.
            screen.select_chunk(0, cx);
        });
        settle(cx);
        let installed = cx.update(|_window, cx| screen.read(cx).diff_view.last_installed_chunk());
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
        screen.update(cx, |screen, _| {
            screen.feedback.note_comment_path(file.clone());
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
        screen.update(cx, |screen, _| screen.feedback.note_comment_path(file));
        screen.update(cx, |screen, _| screen.feedback.read_stored_comments());
        let loaded = cx.update(|_window, cx| screen.read(cx).feedback.comments().to_vec());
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
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
            0
        );
        assert_eq!(chunks_highlight(&screen, cx), Some(0));

        // A comment on the second patch's file, jumped to from the first.
        screen.update(cx, |screen, cx| {
            screen.save_comment("b.txt".to_owned(), DiffSide::Modified, 2, 2, "look", cx);
            screen.jump_to_comment("b.txt", DiffSide::Modified, 2, 2, cx);
        });
        settle(cx);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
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
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
            0
        );

        // A comment on the second patch's line, jumped to from the first.
        screen.update(cx, |screen, cx| {
            screen.save_comment("f.txt".to_owned(), DiffSide::Modified, 100, 100, "look", cx);
            screen.jump_to_comment("f.txt", DiffSide::Modified, 100, 100, cx);
        });
        settle(cx);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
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
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
            0
        );

        // A comment on the third patch's line — the one it owns.
        screen.update(cx, |screen, cx| {
            screen.save_comment("f.txt".to_owned(), DiffSide::Modified, 9, 9, "look", cx);
        });
        // The reviewer wanders to the second patch.
        screen.update(cx, |screen, cx| screen.select_chunk(1, cx));
        settle(cx);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
            1
        );
        assert_eq!(chunks_highlight(&screen, cx), Some(1));

        // Jump back to the comment: it must land on the third patch —
        // the one owning line 9's change — and light its row.
        screen.update(cx, |screen, cx| {
            screen.jump_to_comment("f.txt", DiffSide::Modified, 9, 9, cx);
        });
        settle(cx);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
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
            if let Some(chunks) = screen.diff_view.chunks_mut() {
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
            screen.sidebar.toggle_section(SidebarSection::Files);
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
                    .feedback
                    .comment_outdated()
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
            screen.diff_view.set_chunks(Some(vec![SplitChunk {
                title: "chunk 0".to_owned(),
                diff: chunk_display::fixtures::chunk_patch(10, "TEN2"),
                diff_without_tests: String::new(),
                diff_only_tests: String::new(),
                hunk_ids: vec![0],
                test_hunks: Vec::new(),
            }]));
            screen.refresh_comment_outdated(cx);
        });
        assert!(
            stale(&screen, cx),
            "the moved line marks the comment outdated"
        );

        // And the file leaving the split altogether: the line is gone,
        // the comment is outdated too.
        screen.update(cx, |screen, cx| {
            screen.diff_view.set_chunks(Some(Vec::new()));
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
            screen.diff_view.set_chunks(Some(vec![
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
            ]));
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
                (
                    s.sidebar.section_open(SidebarSection::Patches),
                    s.sidebar.section_open(SidebarSection::Files),
                    s.sidebar.section_open(SidebarSection::Comments),
                    s.sidebar.section_open(SidebarSection::View),
                )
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
        let open =
            cx.update(|_window, cx| screen.read(cx).sidebar.section_open(SidebarSection::Checks));
        assert!(!open, "the section starts folded");
        screen.update(cx, |screen, cx| {
            screen.toggle_sidebar_section(SidebarSection::Checks, cx);
        });
        let (open, patches) = cx.update(|_window, cx| {
            let s = screen.read(cx);
            (
                s.sidebar.section_open(SidebarSection::Checks),
                s.sidebar.section_open(SidebarSection::Patches),
            )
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
                !screen.checks.fetching(),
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
            assert!(screen.checks.fetching(), "the fetch went out");
            // …and a second call with one in flight stands down.
            screen.fetch_checks(cx);
            assert!(screen.checks.fetching(), "the in-flight fetch stands");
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
            screen.session.note_split_started();
        });
        // The runs stand: the header's badge names them while the
        // section stays folded by default.
        screen.update(cx, |screen, _| {
            screen.checks.land(
                Ok(vec![]),
                Ok(vec![PendingWorkflowRun {
                    id: 7,
                    name: "CI".to_owned(),
                    html_url: None,
                }]),
            );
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
            screen.checks.begin_approval(7);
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
            assert_eq!(
                screen.checks.approving_run(),
                Some(7),
                "the approval went out"
            );
            // …and a second call with one in flight stands down.
            screen.approve_workflow_run(8, cx);
            assert_eq!(
                screen.checks.approving_run(),
                Some(7),
                "the in-flight approval stands, the second never rides"
            );
        });
    }

    /// An Actions check run for the re-run tests: the app slug and the
    /// suite the re-run's chain anchors on.
    fn actions_check(
        id: u64,
        name: &str,
        status: &str,
        conclusion: Option<&str>,
        check_suite_id: Option<u64>,
    ) -> CheckRun {
        CheckRun {
            id,
            name: name.to_owned(),
            status: status.to_owned(),
            conclusion: conclusion.map(str::to_owned),
            html_url: None,
            app_slug: Some("github-actions".to_owned()),
            check_suite_id,
            started_at: None,
            completed_at: None,
        }
    }

    /// The re-run controls stand beneath the Checks section's rows when
    /// every check completed and an Actions one failed or was
    /// cancelled — and nowhere else: a running check unsettles the
    /// head, and the pair stands back once the head settles again.
    #[gpui_kit::test]
    fn the_rerun_controls_stand_when_the_head_settled_and_failed(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        screen.update(cx, |screen, _| {
            screen.session.note_split_started();
        });
        // The section opens over a settled, failed head: the pair of
        // controls stands beneath the rows.
        screen.update(cx, |screen, cx| {
            screen.toggle_sidebar_section(SidebarSection::Checks, cx);
            screen.checks.land(
                Ok(vec![
                    actions_check(1, "build", "completed", Some("success"), Some(10)),
                    actions_check(2, "test", "completed", Some("failure"), Some(10)),
                ]),
                Ok(vec![]),
            );
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("rerun-all-jobs").is_some(),
            "the re-run-all control stands"
        );
        assert!(
            cx.debug_bounds("rerun-failed-jobs").is_some(),
            "the re-run-failed control stands"
        );
        // The pair shares the strip evenly: both controls stay inside
        // the sidebar's width — neither spills past its edge.
        let sidebar = cx
            .debug_bounds("review-sidebar")
            .expect("the sidebar draws");
        for selector in ["rerun-all-jobs", "rerun-failed-jobs"] {
            let control = cx.debug_bounds(selector).expect("the control draws");
            assert!(
                control.origin.x + control.size.width <= sidebar.origin.x + sidebar.size.width,
                "{selector} stays inside the sidebar"
            );
        }

        // A check still running: the head has not settled — the pair
        // stands down.
        screen.update(cx, |screen, cx| {
            screen.checks.land(
                Ok(vec![
                    actions_check(1, "build", "in_progress", None, Some(10)),
                    actions_check(2, "test", "completed", Some("failure"), Some(10)),
                ]),
                Ok(vec![]),
            );
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("rerun-all-jobs").is_none(),
            "a running check stands the re-run-all control down"
        );
        assert!(
            cx.debug_bounds("rerun-failed-jobs").is_none(),
            "a running check stands the re-run-failed control down"
        );

        // The head settles again — this time on a cancelled check: the
        // pair stands back, cancelled work counting as worth
        // re-running.
        screen.update(cx, |screen, cx| {
            screen.checks.land(
                Ok(vec![
                    actions_check(1, "build", "completed", Some("success"), Some(10)),
                    actions_check(2, "test", "completed", Some("cancelled"), Some(10)),
                ]),
                Ok(vec![]),
            );
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("rerun-all-jobs").is_some(),
            "the settled head stands the re-run-all control back"
        );
        assert!(
            cx.debug_bounds("rerun-failed-jobs").is_some(),
            "the settled head stands the re-run-failed control back"
        );
    }

    /// The re-run rides one at a time: the in-flight press stands the
    /// screen's busy state and a second press stands down until the
    /// answer lands. The repo has no origin, so the re-run fails fast;
    /// parking stands allowed or the test races the landing.
    #[gpui_kit::test]
    fn the_workflow_rerun_rides_one_at_a_time(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        let repo = crate::testutil::repo_with_branches();
        screen.update(cx, |screen, _| {
            screen.repo_root = repo.path().to_path_buf();
        });
        // The scope stands: a failed Actions check carrying its suite.
        screen.update(cx, |screen, _| {
            screen.checks.land(
                Ok(vec![actions_check(
                    2,
                    "test",
                    "completed",
                    Some("failure"),
                    Some(10),
                )]),
                Ok(vec![]),
            );
        });
        cx.cx.dispatcher.allow_parking();
        screen.update(cx, |screen, cx| {
            screen.rerun_workflow_runs(false, cx);
            assert_eq!(
                screen.checks.rerunning(),
                Some(false),
                "the re-run went out"
            );
            // …and a second call with one in flight stands down.
            screen.rerun_workflow_runs(true, cx);
            assert_eq!(
                screen.checks.rerunning(),
                Some(false),
                "the in-flight re-run stands, the second never rides"
            );
        });
    }

    /// The pull-request section's disposition rides one at a time: the
    /// in-flight press stands the screen's busy state and a second
    /// press stands down until the answer lands. The repo has no
    /// origin, so the job fails before any network; parking stands
    /// allowed or the test races the landing, and the section stands
    /// back up once the answer does.
    #[gpui_kit::test]
    fn the_pull_request_disposition_rides_one_at_a_time(cx: &mut gpui_kit::TestAppContext) {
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
            screen.finalize_pull_request(PrAction::Merge, cx);
            assert_eq!(
                screen.pr_action,
                Some(PrAction::Merge),
                "the merge went out"
            );
            // …and a second press with one in flight stands down.
            screen.finalize_pull_request(PrAction::Close, cx);
            assert_eq!(
                screen.pr_action,
                Some(PrAction::Merge),
                "the in-flight merge stands, the close never rides"
            );
        });
        // The worker's answer lands: the section stands back up.
        wait_for(cx, |cx| {
            cx.update(|_window, cx| screen.read(cx).pr_action).is_none()
        });
        assert!(
            cx.update(|_window, cx| screen.read(cx).pr_action).is_none(),
            "the disposition's answer stands the buttons back up"
        );
    }

    /// The merge's landing takes the trip home: the request has left
    /// for its base branch, and the review — nothing left to review —
    /// pops to the picker, the back button's own trip, landing on the
    /// page underneath.
    #[gpui_kit::test]
    fn the_merge_lands_the_trip_home(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        // The pop's landing spot: a page underneath, as the project
        // screen stands under a real review — the review rides the
        // stack above it.
        let stack = cx.update(|_window, cx| screen.read(cx).stack.clone());
        stack.update(cx, |stack, cx| {
            let under = cx.new(|_| UnderPage);
            stack.push(under, NavMotion::Immediate, cx);
            stack.push(screen.clone(), NavMotion::Immediate, cx);
        });
        screen.update(cx, ReviewScreen::note_pull_request_merged);
        let on_under = cx.update(|_window, cx| {
            stack
                .read(cx)
                .current()
                .cloned()
                .is_some_and(|view| view.downcast::<UnderPage>().is_ok())
        });
        assert!(
            on_under,
            "the merged review went home to the page underneath"
        );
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
        let folded = cx.update(|_window, cx| screen.read(cx).sidebar.collapsed());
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
            (
                s.sidebar.collapsed(),
                s.sidebar.section_open(SidebarSection::Patches),
                s.sidebar.section_open(SidebarSection::Files),
            )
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
            (
                s.sidebar.collapsed(),
                s.sidebar.section_open(SidebarSection::Patches),
                s.sidebar.section_open(SidebarSection::Files),
            )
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
        // The drag's landing: the band's press and drag-move, as they
        // leave a width on the screen.
        screen.update(cx, |screen, cx| {
            screen
                .sidebar
                .begin_resize(gpui_kit::px(0.), gpui_kit::px(200.));
            assert!(
                screen.sidebar.resize_to(
                    gpui_kit::px(500.),
                    gpui_kit::px(120.),
                    gpui_kit::px(800.),
                ),
                "the drag landed a width"
            );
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
            screen.sidebar.toggle_section(SidebarSection::Comments);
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
                    None,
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
            screen.session.finish_dispatch();
            screen.diff_view.set_chunks(Some(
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
            ));
            screen.install_chunk(cx);
            // The comment sits on the second patch's line; the reviewer
            // stands on the first — the click must travel across.
            screen.save_comment("b.txt".to_owned(), DiffSide::Modified, 2, 2, "look", cx);
            screen.sidebar.toggle_section(SidebarSection::Comments);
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
            screen.sidebar.toggle_section(SidebarSection::View);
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
            cx.update(|_window, cx| screen.read(cx).session.regen_context_mode()),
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
            cx.update(|_window, cx| screen.read(cx).session.regen_context_mode()),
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
                    None,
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
            screen.session.finish_dispatch();
            screen.diff_view.set_chunks(Some(chunks.to_vec()));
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
                .diff_view
                .diff_state()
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
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
            0
        );
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).chunk_counts(cx)),
            (2, 2)
        );

        // Without: chunk 0 is nothing but tests — hidden; the selection
        // moves to chunk 1 and installs its diff.
        app.update(cx, |app, _| app.ui.tests_filter = TestsFilter::Without);
        screen.update(cx, ReviewScreen::apply_tests_filter);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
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
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
            0
        );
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
            screen.diff_view.set_chunks(Some(vec![SplitChunk {
                title: "chunk 0".to_owned(),
                diff: chunk_display::fixtures::chunk_patch(10, "TEN2"),
                diff_without_tests: String::new(),
                diff_only_tests: String::new(),
                hunk_ids: vec![0],
                test_hunks: Vec::new(),
            }]));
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
                .diff_view
                .find()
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
                .diff_view
                .find()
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
            cx.update(|_window, cx| screen.read(cx).diff_view.last_installed_chunk()),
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
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
            1,
            "the step lands on the next chunk"
        );
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.last_installed_chunk()),
            1,
            "the stepped chunk installs"
        );

        // Clamped at the last row: it stays put.
        screen.update(cx, |screen, cx| screen.navigate_chunks(true, cx));
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
            1
        );

        // And back down.
        screen.update(cx, |screen, cx| screen.navigate_chunks(false, cx));
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
            0
        );
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.last_installed_chunk()),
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
            screen.diff_view.set_chunk_query("ten".to_owned());
            assert_eq!(screen.searchable_chunk_indices(cx), vec![0]);
            screen.diff_view.set_chunk_query("hundred".to_owned());
            assert_eq!(screen.searchable_chunk_indices(cx), vec![1]);
            // Paths: both chunks' diffs carry f.txt.
            screen.diff_view.set_chunk_query("f.txt".to_owned());
            assert_eq!(screen.searchable_chunk_indices(cx), vec![0, 1]);
            screen.diff_view.set_chunk_query(String::new());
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
        screen.update(cx, |screen, _| screen.session.finish_dispatch());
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
            screen.session.note_blocked(
                "pull request #1 cannot be reviewed yet — the base branch `main` \
                 has changes that have not been fetched from `origin`; \
                 `git fetch origin main` lands them"
                    .to_owned(),
                "main".to_owned(),
            );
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

    /// The Review and Pull Request sections exist for pull-request
    /// reviews alone: a working-tree review carries neither toggle, a
    /// PR review carries both at the sidebar's bottom — the request's
    /// section standing after the review section.
    #[gpui_kit::test]
    fn the_pr_sections_exist_for_pull_requests_alone(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        // The working-tree review: no PR sections at all.
        let (_screen, cx) = review_over(
            cx,
            DiffMode::Unified,
            &display,
            std::slice::from_ref(&first),
        );
        settle(cx);
        assert!(
            cx.debug_bounds("sidebar-review-toggle").is_none(),
            "a working-tree review carries no review section"
        );
        assert!(
            cx.debug_bounds("sidebar-pr-toggle").is_none(),
            "a working-tree review carries no pull-request section"
        );
        // The pull-request review: both sections stand — the page over
        // the diff, the split having run.
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        screen.update(cx, |screen, _| {
            screen.session.note_split_started();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("sidebar-review-toggle").is_some(),
            "a pull-request review carries the review section"
        );
        assert!(
            cx.debug_bounds("sidebar-pr-toggle").is_some(),
            "a pull-request review carries the pull-request section"
        );
        // Both start closed like the other secondary sections.
        let open = cx.update(|_window, cx| {
            let sidebar = &screen.read(cx).sidebar;
            (
                sidebar.section_open(SidebarSection::Review),
                sidebar.section_open(SidebarSection::PullRequest),
            )
        });
        assert!(
            !open.0 && !open.1,
            "both pull-request sections start closed"
        );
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
                !screen.feedback.discussion_fetching(),
                "a working-tree review fetches no discussion"
            );
            screen.fetch_reviews(cx);
            assert!(
                !screen.feedback.reviews_fetching(),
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
            assert!(screen.feedback.discussion_fetching(), "the fetch went out");
            // …and a second call with one in flight stands down.
            screen.fetch_discussion(cx);
            assert!(
                screen.feedback.discussion_fetching(),
                "the in-flight fetch stands"
            );
            // The reviews ride the open the same way: the fetch goes
            // out, and a second call with one in flight stands down.
            screen.fetch_reviews(cx);
            assert!(
                screen.feedback.reviews_fetching(),
                "the reviews fetch went out"
            );
            screen.fetch_reviews(cx);
            assert!(
                screen.feedback.reviews_fetching(),
                "the in-flight reviews fetch stands"
            );
        });
    }

    /// A pull-request review's first open stands on the diff: the
    /// split dispatches at once like every other review's, and the
    /// description's and the reviews' fetches ride beside it — the
    /// overview sheet reads the description and the sidebar lists the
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
                screen.session.split_started(),
                screen.session.loading(),
                screen.feedback.discussion_fetching(),
                screen.feedback.reviews_fetching(),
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
            assert!(screen.session.loading(), "every review splits at once");
        });
    }

    /// The page stands on the diff from the open — no tab bar rides it,
    /// the diff's sidebar stands beside it — and the pull request's
    /// description stands rendered nowhere on the page: the fetch's
    /// answer lands for the Overview sheet alone, and the page stands
    /// unchanged.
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
        // The description lands: the page stands unchanged — the
        // description rides the overview sheet alone, never the page.
        screen.update(cx, |screen, _| {
            screen.note_discussion_landed(PullRequestDiscussion {
                body: "Fixes the thing.".to_owned(),
                author: "octo".to_owned(),
                author_avatar: None,
                created_at: "2026-12-01T10:00:00Z".to_owned(),
                head_repo: None,
                head_ref: "feature".to_owned(),
                base_ref: "main".to_owned(),
                fork: false,
                comments: Vec::new(),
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
                !screen.feedback.discussion_fetching(),
                "an unfetched section is not refreshed"
            );
            assert!(
                !screen.feedback.reviews_fetching(),
                "neither is an unfetched one"
            );
            // Fetched: the update dispatches a refresh…
            screen.note_discussion_landed(rediff_core::github::PullRequestDiscussion {
                body: String::new(),
                author: "octo".to_owned(),
                author_avatar: None,
                created_at: "2026-12-24T10:00:00Z".to_owned(),
                head_repo: None,
                head_ref: String::new(),
                base_ref: "main".to_owned(),
                fork: false,
                comments: Vec::new(),
            });
            screen.note_pr_request_updated(cx);
            assert!(
                screen.feedback.discussion_fetching(),
                "the update refreshed the fetched section"
            );
            assert!(
                !screen.feedback.reviews_fetching(),
                "the unfetched reviews stand until their fetch lands"
            );
            // …and a refresh in flight is not queued behind: a second
            // update stands down.
            screen.note_pr_request_updated(cx);
            assert!(
                screen.feedback.discussion_fetching(),
                "the in-flight refresh stands"
            );
            // The reviews ride their own footing: once fetched, the
            // same update refreshes them while the description's
            // refresh stands in flight.
            screen.note_reviews_landed(vec![], cx);
            screen.note_pr_request_updated(cx);
            assert!(
                screen.feedback.reviews_fetching(),
                "the update refreshed the fetched reviews"
            );
            assert!(
                screen.feedback.discussion_fetching(),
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
            assert!(
                screen.repo_watch.outdated(),
                "the head move raised the banner"
            );
            // A banner already standing needs no second raise.
            screen.note_pr_head_moved(cx);
            assert!(screen.repo_watch.outdated(), "the standing banner stands");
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
            assert!(
                !screen.repo_watch.outdated(),
                "a non-pull-request review stands"
            );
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
            screen.repo_watch.raise_banner(true, 2);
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
            screen.repo_watch.raise_banner(true, 0);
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
            screen.repo_watch.raise_banner(false, 1);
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
            screen.repo_watch.raise();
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
            screen.repo_watch.raise_banner(false, 1);
        });
        // The worker is a real thread: parking stands allowed for the
        // wakes its replies trigger.
        cx.cx.dispatcher.allow_parking();

        // The click: the flag stands with the job out.
        cx.update(|_window, cx| {
            screen.update(cx, ReviewScreen::stage_all_and_resplit);
        });
        let staging = cx.update(|_window, cx| screen.read(cx).session.staging());
        assert!(staging, "the screen's stage flag stands with the click");

        // A second click while one runs stands down — no duplicate job
        // queued.
        cx.update(|_window, cx| {
            screen.update(cx, ReviewScreen::stage_all_and_resplit);
        });
        let staging = cx.update(|_window, cx| screen.read(cx).session.staging());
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
            staging = cx.update(|_window, cx| screen.read(cx).session.staging());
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
        let loading = cx.update(|_window, cx| screen.read(cx).session.loading());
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
                .feedback
                .reviews()
                .and_then(rediff_core::github::review_verdict)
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
                .feedback
                .reviews()
                .and_then(rediff_core::github::review_verdict)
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
        screen.update(cx, |screen, _| screen.session.note_split_started());
        settle(cx);
        let before = cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk());
        assert_eq!(before, 0, "the page stands on the first chunk");
        // The step walks down…
        screen.update(cx, |screen, cx| screen.navigate(true, cx));
        assert_ne!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
            before,
            "the step walks the chunks down"
        );
        // …and back up.
        screen.update(cx, |screen, cx| screen.navigate(false, cx));
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
            before,
            "the step walks back up"
        );
    }

    /// The Review section's controls: the review comment box and the
    /// Approve, Request changes, and Comment buttons — drawn once the
    /// section opens, waiting behind the toggle while it stands closed.
    /// The constructor builds the review comment box through the window
    /// handle; the test's window is not registered yet at construction,
    /// so the fixture installs the box the same way the constructor
    /// would — over a real window.
    #[gpui_kit::test]
    fn the_review_section_draws_its_verdict_controls(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        // The page stands over the diff — the split has run.
        screen.update(cx, |screen, _| {
            screen.session.note_split_started();
        });
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| {
                let weak = screen.weak_self.clone();
                screen.review_body = Some(
                    cx.new(|cx| CommentInput::new(window, cx, "Comment on the review…", weak)),
                );
            });
        });
        settle(cx);
        // Closed by default: the controls wait behind the toggle.
        assert!(
            cx.debug_bounds("pr-approve").is_none(),
            "the verdict controls wait behind the closed section"
        );
        assert!(
            cx.debug_bounds("pr-comment").is_none(),
            "the Comment button waits behind the closed section too"
        );
        screen.update(cx, |screen, cx| {
            screen.sidebar.toggle_section(SidebarSection::Review);
            cx.notify();
        });
        settle(cx);
        // All three buttons draw — and all stand where the eye can
        // reach: each button's bounds fit inside the sidebar's, and no
        // two stand over one another. A bounds check alone would not
        // catch a button laid out past the sidebar's edge under the
        // diff pane.
        let approve = cx
            .debug_bounds("pr-approve")
            .expect("the Approve button draws in the open section");
        let reject = cx
            .debug_bounds("pr-request-changes")
            .expect("the Request changes button draws in the open section");
        let comment = cx
            .debug_bounds("pr-comment")
            .expect("the Comment button draws in the open section");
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
            comment.origin.x + comment.size.width <= sidebar_right,
            "the Comment button stays inside the sidebar: {comment:?} vs {sidebar:?}"
        );
        assert!(
            approve.origin.x + approve.size.width <= reject.origin.x,
            "Approve and Request changes stand side by side, not over \
             one another: approve {approve:?}, reject {reject:?}"
        );
        // The three content widths do not fit the sidebar's default
        // width, so the row wraps: the Comment button stands beneath
        // the verdict buttons, clear of them — never over one another.
        assert!(
            reject.origin.y + reject.size.height <= comment.origin.y,
            "the Comment button wraps beneath the verdict buttons, \
             clear of them: reject {reject:?}, comment {comment:?}"
        );
        // The review comment box rides with them.
        let has_body = cx.update(|_window, cx| screen.read(cx).review_body.is_some());
        assert!(
            has_body,
            "a pull-request review carries the review comment box"
        );
    }

    /// The Pull Request section's controls: the request's Merge and
    /// Close — drawn once the section opens, waiting behind its own
    /// toggle while it stands closed, and standing after the Review
    /// section's toggle beneath them.
    #[gpui_kit::test]
    fn the_pull_request_section_draws_its_merge_and_close(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) =
            review_over_target(cx, DiffMode::Unified, pr_target(), &display, &[first]);
        // The page stands over the diff — the split has run.
        screen.update(cx, |screen, _| {
            screen.session.note_split_started();
        });
        settle(cx);
        // Closed by default: the buttons wait behind the toggle.
        assert!(
            cx.debug_bounds("pr-merge").is_none(),
            "the disposition buttons wait behind the closed section"
        );
        screen.update(cx, |screen, cx| {
            screen.sidebar.toggle_section(SidebarSection::PullRequest);
            cx.notify();
        });
        settle(cx);
        // Both buttons draw — and both stand where the eye can reach:
        // each button's bounds fit inside the sidebar's, and the two do
        // not overlap.
        let merge = cx
            .debug_bounds("pr-merge")
            .expect("the Merge button draws in the open section");
        let close = cx
            .debug_bounds("pr-close")
            .expect("the Close button draws in the open section");
        let sidebar = cx
            .debug_bounds("review-sidebar")
            .expect("the sidebar draws");
        let sidebar_right = sidebar.origin.x + sidebar.size.width;
        assert!(
            merge.origin.x + merge.size.width <= sidebar_right,
            "the Merge button stays inside the sidebar: {merge:?} vs {sidebar:?}"
        );
        assert!(
            close.origin.x + close.size.width <= sidebar_right,
            "the Close button stays inside the sidebar: {close:?} vs {sidebar:?}"
        );
        assert!(
            merge.origin.x + merge.size.width <= close.origin.x,
            "the two buttons stand side by side, not over one another: \
             merge {merge:?}, close {close:?}"
        );
        // The section stands after the Review section: its toggle sits
        // beneath the review toggle, and the buttons beneath that.
        let review_toggle = cx
            .debug_bounds("sidebar-review-toggle")
            .expect("the Review section's toggle draws");
        let pr_toggle = cx
            .debug_bounds("sidebar-pr-toggle")
            .expect("the Pull Request section's toggle draws");
        assert!(
            review_toggle.origin.y + review_toggle.size.height <= pr_toggle.origin.y,
            "the pull-request section stands after the review section: \
             pr {pr_toggle:?}, review {review_toggle:?}"
        );
        assert!(
            pr_toggle.origin.y + pr_toggle.size.height <= merge.origin.y,
            "the disposition buttons ride beneath their own toggle: \
             merge {merge:?}, pr {pr_toggle:?}"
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
    /// itself, so there is no sync control of its own anymore. The
    /// control stands only while a comment is worth copying: an empty
    /// section draws none, and neither does one whose comments all
    /// went outdated.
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
            screen.session.note_split_started();
            screen.sidebar.toggle_section(SidebarSection::Comments);
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("copy-comments").is_none(),
            "no comment stands to copy — the control waits"
        );
        assert!(
            cx.debug_bounds("sync-comments").is_none(),
            "the sync control is gone — publishing rides the review"
        );

        // The first comment lands: the control heads the section now.
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("copy-comments").is_some(),
            "the copy control heads the section once a comment stands"
        );

        // The split moves on: the comment goes outdated — nothing
        // stands to copy, the control waits again while the row and
        // its tag stand on.
        screen.update(cx, |screen, cx| {
            screen.diff_view.set_chunks(Some(vec![SplitChunk {
                title: "chunk 0".to_owned(),
                diff: chunk_display::fixtures::chunk_patch(10, "TEN2"),
                diff_without_tests: String::new(),
                diff_only_tests: String::new(),
                hunk_ids: vec![0],
                test_hunks: Vec::new(),
            }]));
            screen.refresh_comment_outdated(cx);
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("copy-comments").is_none(),
            "every comment outdated — nothing to copy, the control waits"
        );
        assert!(
            cx.debug_bounds("comment-row-comment-f.txt-modified-10-10")
                .is_some(),
            "the outdated comment's row stands"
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
            screen.sidebar.toggle_section(SidebarSection::Comments);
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

    /// Every comment row carries its own delete control: the withdrawal
    /// stands on the row itself, keyed to the comment it removes — two
    /// rows stand two controls, each named by its own comment.
    #[gpui_kit::test]
    fn every_comment_row_carries_a_delete_control(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let chunks = [file_chunk("a.txt", "NEW_A"), file_chunk("b.txt", "NEW_B")];
        let display = chunk_display::fixtures::display_patch();
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &chunks);
        screen.update(cx, |screen, cx| {
            screen.save_comment("a.txt".to_owned(), DiffSide::Modified, 2, 2, "first", cx);
            screen.save_comment("b.txt".to_owned(), DiffSide::Modified, 2, 2, "second", cx);
            screen.sidebar.toggle_section(SidebarSection::Comments);
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("comment-row-comment-a.txt-modified-2-2")
                .is_some(),
            "the first row draws"
        );
        assert!(
            cx.debug_bounds("comment-row-comment-b.txt-modified-2-2")
                .is_some(),
            "the second row draws"
        );
        // The delete control stands on each row's author line, named
        // by the comment it withdraws.
        assert!(
            cx.debug_bounds("delete-comment-comment-a.txt-modified-2-2")
                .is_some(),
            "the first row carries its delete control"
        );
        assert!(
            cx.debug_bounds("delete-comment-comment-b.txt-modified-2-2")
                .is_some(),
            "the second row carries its delete control"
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
            screen.sidebar.toggle_section(SidebarSection::Comments);
            cx.notify();
        });
        settle(cx);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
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
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
            0,
            "the row's jump never saw the copy button's press"
        );
        assert!(
            cx.update(|_window, cx| screen.read(cx).comment_flash.is_none()),
            "no card flashed — the jump never ran"
        );
    }

    /// The delete control's click stays out of the row's: pressing the
    /// button withdraws the comment — the store loses it, the row goes
    /// with it, and the section's copy control waits behind the emptied
    /// list. The row beneath never sees the press: the selection stands
    /// where it was and no card flashes.
    #[gpui_kit::test]
    fn the_delete_control_removes_the_comment_without_jumping_the_row(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let chunks = [file_chunk("a.txt", "NEW_A"), file_chunk("b.txt", "NEW_B")];
        let display = chunk_display::fixtures::display_patch();
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &chunks);
        screen.update(cx, |screen, cx| {
            // The comment sits on the second patch's line; the reviewer
            // stands on the first — a row click would travel across.
            screen.save_comment("b.txt".to_owned(), DiffSide::Modified, 2, 2, "look", cx);
            screen.sidebar.toggle_section(SidebarSection::Comments);
            cx.notify();
        });
        settle(cx);
        let row = "comment-row-comment-b.txt-modified-2-2";
        assert!(cx.debug_bounds(row).is_some(), "the row draws");

        // The real click on the row's delete control.
        let button = cx
            .debug_bounds("delete-comment-comment-b.txt-modified-2-2")
            .expect("the delete control draws");
        cx.simulate_click(button.center(), gpui_kit::Modifiers::default());
        settle(cx);

        // The comment left the store — and with it the row and the
        // section's copy control.
        let comments = cx.update(|_window, cx| screen.read(cx).feedback.comments().len());
        assert_eq!(comments, 0, "the delete withdrew the comment");
        assert!(
            cx.debug_bounds(row).is_none(),
            "the withdrawn comment's row is gone"
        );
        assert!(
            cx.debug_bounds("copy-comments").is_none(),
            "nothing stands to copy — the section's control waits"
        );
        // The row did not jump: the selection stands, no card flashed.
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).diff_view.selected_chunk()),
            0,
            "the row's jump never saw the delete button's press"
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
        let comment = cx.update(|_window, cx| screen.read(cx).feedback.comments()[0].clone());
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
                .feedback
                .comments()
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
        let comments = cx.update(|_window, cx| screen.read(cx).feedback.comments().len());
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
        let drafts = cx.update(|_window, cx| screen.read(cx).feedback.comments().len());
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
            screen.feedback.stand_cached_threads(vec![thread_fixture(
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

    /// The thread card's comments carry the copy control: the comment's
    /// own text rides to the clipboard at one click, and the word
    /// answers beside the control. Whose words they are makes no
    /// difference — the fixture's comment stands another author's, and
    /// it carries the control all the same.
    #[gpui_kit::test]
    fn the_thread_comments_carry_the_copy_control(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first]);
        screen.update(cx, |screen, cx| {
            screen.feedback.stand_cached_threads(vec![thread_fixture(
                vec![thread_comment_fixture(10, Some(10))],
                false,
            )]);
            cx.notify();
        });
        settle(cx);
        let copy = cx
            .debug_bounds("thread-copy-10")
            .expect("the thread comment carries its copy control");
        cx.simulate_click(copy.center(), gpui_kit::Modifiers::default());
        settle(cx);
        let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            clipboard.as_deref(),
            Some("check this"),
            "the comment's own text rides the copy"
        );
        assert!(
            cx.debug_bounds("thread-copy-10-copied").is_some(),
            "the word answers beside the control"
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
            screen.feedback.stand_cached_threads(vec![thread_fixture(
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
            screen.feedback.stand_cached_threads(vec![thread_fixture(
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
            screen
                .feedback
                .stand_cached_threads(vec![thread_fixture(vec![comment], false)]);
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
            screen
                .feedback
                .stand_cached_threads(vec![thread_fixture(vec![comment], false)]);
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
            screen.feedback.stand_cached_threads(vec![thread_fixture(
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
            screen.feedback.stand_cached_threads(vec![thread_fixture(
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
            screen.feedback.stand_cached_threads(vec![thread_fixture(
                vec![thread_comment_fixture(10, Some(10))],
                false,
            )]);
            // The optimistic card stands up through the store's own
            // hand: the fresh store's first reply takes seq 1.
            screen.feedback.begin_reply(10, "Looks good to me.");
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
            screen.feedback.stand_cached_threads(vec![thread_fixture(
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
                screen.feedback.reply_draft().is_none(),
                screen
                    .feedback
                    .optimistic_replies()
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
            screen.feedback.stand_cached_threads(vec![thread_fixture(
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
                screen.feedback.reply_draft().is_none(),
                screen
                    .feedback
                    .optimistic_replies()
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
            screen.feedback.stand_cached_threads(vec![thread_fixture(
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
            screen.feedback.stand_cached_threads(vec![thread_fixture(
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
                screen.feedback.threads().is_none_or(|threads| {
                    threads.iter().all(|thread| {
                        thread
                            .comments
                            .iter()
                            .all(|comment| comment.database_id != 10)
                    })
                }),
                screen.feedback.pending_deletes().contains(&10),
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
            screen.feedback.stand_cached_threads(vec![thread_fixture(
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
                .feedback
                .edit_draft()
                .map(|draft| draft.input.read(cx).value(cx).to_string())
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
                    .feedback
                    .edit_draft()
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
                screen.feedback.edit_draft().is_none(),
                screen.feedback.threads().and_then(|threads| {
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
