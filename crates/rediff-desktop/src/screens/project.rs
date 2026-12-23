//! The Project screen: the opened folder, its picker list and search
//! input, the refresh flow when the view is re-entered, the repo watcher
//! that keeps the list current while the view shows, and starting a
//! review — a row click or Enter pushes the review page over this one.
//!
//! The picker is a `ListState` driven by [`PickerDelegate`]: section 0
//! carries the staged row (hidden when the tree is clean), section
//! 1 the local branches, section 2 the remote-tracking refs without a
//! local twin, section 3 the open pull requests of the project's
//! GitHub origin (hidden when the integration does not apply).
//! Filtering is instant as the search updates.

use std::path::PathBuf;

use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, Focusable as _, FontWeight, IntoElement,
    Render, Subscription, Task, WeakEntity, Window,
    base::{NavMotion, NavStackState},
    component::{
        ActiveTheme as _, Icon, IconName, IndexPath, Sizable as _,
        button::{Button, ButtonVariants as _},
        diff::DiffMode,
        h_flex,
        input::{InputEvent, InputState},
        list::{List, ListDelegate, ListEvent, ListItem, ListState},
        tag::Tag,
        theme::ColorName,
        v_flex,
    },
    div,
    prelude::*,
};

use rediff_core::{git::WorkingTreeStats, github::PullRequest};

use crate::{
    app::{self, RediffApp, Toast},
    comments::Reviewer,
    entity, pr_cache,
    screens::review::ReviewScreen,
    settings::DiffModePref,
    worker::{self, Outcome, ProjectInfo, ReviewTarget, WorkerHandle},
};

/// The uncommitted row's label — and the text the search matches it
/// against.
const STAGED_LABEL: &str = "staged changes";

pub struct ProjectScreen {
    /// Set at construction (by the time a project opens, the root's weak
    /// handle is long set): toasts travel through it.
    weak: Option<WeakEntity<RediffApp>>,
    /// The screen's own handle, attached right after construction — the
    /// list's rows reach `open_review` through it.
    weak_self: Option<WeakEntity<Self>>,
    /// The navigation stack, shared with the root — opening a review is a
    /// push on it.
    stack: Entity<NavStackState>,
    folder: PathBuf,
    repo_root: PathBuf,
    /// The git state the picker list was last built from: a refresh that
    /// reads the same state changes nothing, one that reads a moved state
    /// updates the rows in place.
    info: ProjectInfo,
    /// The topbar's search input, owned here so typing filters this
    /// screen's picker. Read by the root during its render.
    pub(crate) search: Entity<InputState>,
    list: Entity<ListState<PickerDelegate>>,
    /// Kept alive for the screen's lifetime — dropping a subscription
    /// detaches the event wiring. The search and the list are never
    /// replaced, so the wiring stands across every refresh.
    ///
    /// Write-only by design: nothing reads the handles back, the field
    /// exists purely for the subscriptions' `Drop` side effect — the
    /// screen must own them until it dies.
    #[expect(dead_code)]
    subs: Vec<Subscription>,
    window_handle: AnyWindowHandle,
    worker: WorkerHandle,
    /// Stamps every dispatched job; superseded results are ignored.
    generation: u64,
}

impl ProjectScreen {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        weak: Option<WeakEntity<RediffApp>>,
        stack: Entity<NavStackState>,
        folder: PathBuf,
        info: &ProjectInfo,
        window_handle: AnyWindowHandle,
        worker: WorkerHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // The delegate's handle to the screen is attached by `set_weak_self`
        // right after construction — the list exists before the screen.
        let mut delegate = PickerDelegate::new(None, info);
        // The stored list stands up at once: entering the project shows
        // the last fetched pull requests while the fresh fetch runs in
        // the background — the cache is a floor under the list, never
        // the list itself.
        if let Some(cached) = pr_cache::lookup(pr_cache::default_dir().as_deref(), &info.repo_root)
        {
            delegate.update_pull_requests(&cached);
        }
        // The search input and the list need the window at hand; they are
        // built once and never replaced — every refresh updates the
        // delegate's rows in place.
        let search = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_placeholder("Search branches…", window, cx);
            input
        });
        let list = cx.new(|cx| ListState::new(delegate, window, cx));
        let subs = Self::wire(cx, &search, &list);
        Self::spawn_repo_watch(cx);
        Self {
            weak,
            weak_self: None,
            stack,
            folder,
            repo_root: info.repo_root.clone(),
            info: info.clone(),
            search,
            list,
            subs,
            window_handle,
            worker,
            generation: 0,
        }
    }

    /// The screen's own handle, attached by the root right after
    /// construction — the rows' click handlers reach `open_review`
    /// through it.
    pub fn set_weak_self(&mut self, weak: WeakEntity<Self>, cx: &mut Context<Self>) {
        self.weak_self = Some(weak.clone());
        self.list
            .update(cx, |list, _| list.delegate_mut().set_weak(weak));
    }

    /// A picker row was clicked (or Enter pressed): push a fresh review
    /// page over the picker and start the session. The page pops itself
    /// on its back button.
    pub fn open_review(&self, target: ReviewTarget, cx: &mut Context<Self>) {
        let stack = self.stack.clone();
        // One physical click reaches us twice (row on_click + the list's
        // Confirm); the second would stack a redundant page.
        let already = stack
            .read(cx)
            .current()
            .cloned()
            .and_then(|view| view.downcast::<ReviewScreen>().ok())
            .is_some_and(|review| review.update(cx, |r, _| r.loading && r.target == target));
        if already {
            return;
        }
        let Some(mode) = entity::read_weak(self.weak.as_ref(), cx, |root| root.ui.diff_mode) else {
            return;
        };
        let mode = match mode {
            DiffModePref::Unified => DiffMode::Unified,
            // Split stands as it is; Dynamic stands at split until the
            // first chunk's files resolve it.
            DiffModePref::Split | DiffModePref::Dynamic => DiffMode::Split,
        };
        // The reviewer behind the session's comments: the repository's
        // git identity, plus the signed-in GitHub account's login and
        // avatar — stamped on every comment the review writes.
        let auth = crate::github_auth::load();
        let reviewer = Reviewer {
            name: self.info.identity.name.clone(),
            email: self.info.identity.email.clone(),
            login: auth.as_ref().and_then(|auth| auth.login.clone()),
            avatar_url: auth.as_ref().and_then(|auth| auth.avatar_url.clone()),
        };
        let review = cx.new(|cx| {
            ReviewScreen::new(
                self.weak.clone(),
                stack.clone(),
                self.window_handle,
                self.worker.clone(),
                self.repo_root.clone(),
                target,
                mode,
                reviewer,
                cx,
            )
        });
        let weak_self = review.downgrade();
        review.update(cx, |screen, cx| {
            screen.set_weak_self(weak_self);
            // The reviewer's avatar, when the stored sign-in names the
            // account but carries no image yet: the API's answer stands
            // back in the store and onto the reviewer.
            screen.maybe_fetch_reviewer_avatar(cx);
        });
        stack.update(cx, |stack, cx| {
            stack.push(review.clone(), NavMotion::Immediate, cx);
        });
        cx.notify();

        if !review.update(cx, ReviewScreen::start) {
            // The worker is gone: take the page back off the stack.
            stack.update(cx, |stack, cx| {
                stack.pop(NavMotion::Immediate, cx);
            });
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
        }
    }

    /// Search + list event wiring. Every search change re-filters the
    /// picker list instantly; Enter confirms the selected row — clicks
    /// are handled by the rows themselves.
    fn wire(
        cx: &mut Context<Self>,
        search: &Entity<InputState>,
        list: &Entity<ListState<PickerDelegate>>,
    ) -> Vec<Subscription> {
        let search_sub = cx.subscribe(search, |screen, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                screen.on_search_changed(&input, cx);
            }
        });
        let list_sub = cx.subscribe(list, |screen, _list, ev: &ListEvent, cx| {
            if let ListEvent::Confirm(ix) = ev
                && let Some(target) = screen.target_at(ix.section, ix.row, cx)
            {
                screen.open_review(target, cx);
            }
        });
        vec![search_sub, list_sub]
    }

    /// The `/` keybinding: put the cursor in the branch search. Takes
    /// the window the action listener already holds — a
    /// `window_handle.update` round trip would re-enter `update_window`
    /// while key dispatch holds it, and fail with "window not found".
    /// (`&mut Window` is required by `FocusHandle::focus` — clippy's
    /// needless-pass-by-ref-mut false-positives through the temporary
    /// chain.)
    #[allow(clippy::needless_pass_by_ref_mut)]
    pub fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.read(cx).focus_handle(cx).focus(window, cx);
    }

    /// Re-read the branch list + current marker: the tree may have moved
    /// outside the app while a review page covered this one, and the
    /// watcher asks for the same read every poll while the view shows.
    /// The answer lands in [`apply_info`](Self::apply_info), which
    /// changes the picker only when the state actually moved.
    pub fn refresh_branches(&mut self, cx: &mut Context<Self>) {
        let repo = self.repo_root.clone();
        self.generation += 1;
        let generation = self.generation;
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self
            .worker
            .send(worker::Job::RefreshBranches { repo, reply: tx })
        {
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    // Stale (a newer job took over): ignore.
                    if generation != screen.generation {
                        return;
                    }
                    match outcome {
                        Some(Outcome::Project(Ok(info))) => screen.apply_info(&info, cx),
                        Some(Outcome::Project(Err(err))) => {
                            crate::app::toast(screen.weak.as_ref(), Toast::Error, err, cx);
                        }
                        _ => {}
                    }
                });
            }
        })
        .detach();
    }

    /// The stage-all strip's button: `git add -A` through the worker —
    /// every uncommitted change lands in the index, and the staged
    /// review reads them. The success toast names the count the picker
    /// read before the stage; the list refreshes at once, so the strip
    /// falls with the leftovers.
    fn stage_all(&mut self, cx: &mut Context<Self>) {
        let repo = self.repo_root.clone();
        let count = self.info.unstaged.unwrap_or_default();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::StageAll { repo, reply: tx }) {
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| match outcome {
                    Some(Outcome::Staged(Ok(()))) => {
                        crate::app::toast(
                            screen.weak.as_ref(),
                            Toast::Success,
                            format!(
                                "Staged {count} file{} into the index",
                                if count == 1 { "" } else { "s" },
                            ),
                            cx,
                        );
                        screen.refresh_branches(cx);
                    }
                    Some(Outcome::Staged(Err(err))) => {
                        crate::app::toast(
                            screen.weak.as_ref(),
                            Toast::Error,
                            format!("cannot stage the changes: {err}"),
                            cx,
                        );
                    }
                    // The job was dropped (a newer one took over) or
                    // the worker went away mid-job: nothing landed.
                    _ => {
                        crate::app::toast(
                            screen.weak.as_ref(),
                            Toast::Error,
                            "the stage-all job was lost — try again",
                            cx,
                        );
                    }
                });
            }
        })
        .detach();
    }

    /// The repo watcher: while this page is the one on top of the stack,
    /// re-read the git state behind the branch list every
    /// [`REPO_WATCH_INTERVAL`](worker::REPO_WATCH_INTERVAL) and let
    /// `refresh_branches` apply whatever moved. The loop rides the screen
    /// entity: a superseded project drops with its watcher; a covered one
    /// wakes only to find itself not on top and sleeps again.
    fn spawn_repo_watch(cx: &Context<Self>) {
        crate::screens::spawn_repo_watch(cx, |screen, cx| {
            if screen.is_current_page(cx) {
                screen.refresh_branches(cx);
            }
        });
    }

    /// Ask the worker for the open pull requests of this project's
    /// GitHub origin — dispatched once, when the project opens. The
    /// answer lands in the picker's Pull Requests section; `Ok(None)` —
    /// no GitHub origin or no stored sign-in — clears the rows (a
    /// failed fetch, by contrast, leaves them as they stand), while an
    /// error toasts the reason. Returns whether the job went out: the
    /// caller stands the status bar's entry up when it did — this
    /// method runs while the project opens, inside the root's own
    /// update, and updating the root from here would nest into the
    /// very update that is standing.
    // GPUI's convention hands every method a `&mut Context`; this one
    // only spawns off it (`spawn` takes `&self`) — the same convention
    // clash the picker's other allow-bears carry.
    #[allow(clippy::needless_pass_by_ref_mut)]
    pub fn fetch_pull_requests(&self, cx: &mut Context<Self>) -> bool {
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self
            .worker
            .send(worker::Job::FetchPullRequests { repo, reply: tx })
        {
            return false;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| apply_pull_outcome(screen, outcome, cx));
            }
        })
        .detach();
        true
    }

    /// The repository root the screen was opened at — the root's PR
    /// watcher reads it to fetch the project's pull requests on its own
    /// cadence.
    pub fn repo_root(&self) -> &std::path::Path {
        &self.repo_root
    }

    /// Stand the picker's rows up on a fresh pull-request list — the
    /// root's PR watcher's forward. The rows swap only when what they
    /// show moved: a list differing only in the head SHA or the
    /// activity stamp carries the same rows, and leaves the picker —
    /// and its selection — undisturbed. `true` when the rows swapped,
    /// so the caller stands the cache up on the fresh list.
    pub fn apply_pulled_requests(&self, pulls: &[PullRequest], cx: &mut Context<Self>) -> bool {
        let differs = {
            let list = self.list.read(cx);
            list.delegate().pull_requests_differ(pulls)
        };
        if !differs {
            return false;
        }
        self.apply_pull_requests(pulls, cx);
        true
    }

    /// Apply a fresh pull-request answer to the standing list: the
    /// delegate's rows swap in place and re-filter with the standing
    /// query. The selection goes with the rows — the row it pointed at
    /// may be gone or moved.
    fn apply_pull_requests(&self, pulls: &[PullRequest], cx: &mut Context<Self>) {
        let list = self.list.clone();
        list.update(cx, |list, cx| {
            list.delegate_mut().update_pull_requests(pulls);
            cx.notify();
        });
        let _ = self.window_handle.update(cx, |_view, window, cx| {
            list.update(cx, |list, cx| list.set_selected_index(None, window, cx));
        });
        cx.notify();
    }

    /// Whether this screen is the page on top of the navigation stack:
    /// the watcher only re-reads git state for the page actually showing
    /// it — a review page covering the picker, the settings page, any
    /// other: nothing to keep current.
    fn is_current_page(&self, cx: &Context<Self>) -> bool {
        self.stack
            .read(cx)
            .current()
            .is_some_and(|view| view.entity_id() == cx.entity_id())
    }

    /// Apply a fresh worker answer to the standing list. The state the
    /// picker was built from and the answer agree: nothing happens —
    /// rows, search query and selection stand as they were. They
    /// disagree: the delegate's rows swap in place and re-filter with the
    /// standing query. The search input and the list entity are never
    /// replaced — the wiring in `new` stays bound to them.
    fn apply_info(&mut self, info: &ProjectInfo, cx: &mut Context<Self>) {
        if *info == self.info {
            return;
        }
        self.info = info.clone();
        let list = self.list.clone();
        list.update(cx, |list, cx| {
            list.delegate_mut().update_info(info);
            cx.notify();
        });
        // The rows may have moved under the keyboard selection: drop it
        // so Enter cannot confirm a row that is no longer what it looked
        // like. The delegate's row highlight goes with `update_info`.
        let _ = self.window_handle.update(cx, |_view, window, cx| {
            list.update(cx, |list, cx| list.set_selected_index(None, window, cx));
        });
        cx.notify();
    }

    fn on_search_changed(&self, input: &Entity<InputState>, cx: &mut Context<Self>) {
        let text = input.read(cx).value().to_string();
        let list = self.list.clone();
        // `set_query` needs the window; the entity read needed the app
        // context — both arrive here.
        let _ = self.window_handle.update(cx, |_view, window, cx| {
            list.update(cx, |list, cx| list.set_query(text.trim(), window, cx));
        });
    }

    /// The review target at filtered row `row` of section `section`, if
    /// any.
    fn target_at(&self, section: usize, row: usize, cx: &gpui_kit::App) -> Option<ReviewTarget> {
        self.list.read(cx).delegate().target_at(section, row)
    }

    /// An arrow key in the branch search: step the list's selection one
    /// filtered row down (`down`) or up, clamped at both ends. The
    /// search selects the first match on the last keystroke — and a
    /// step from no selection lands on the first row — so this usually
    /// only moves it; the list itself never takes focus.
    // The `&mut Window` / `&mut Context` are forwarded to the list
    // entity's own methods, which take them mutably — the same
    // false positive `focus_search` carries.
    #[allow(clippy::needless_pass_by_ref_mut)]
    pub fn navigate_search(&self, down: bool, window: &mut Window, cx: &mut Context<Self>) {
        let list = self.list.clone();
        list.update(cx, |list, cx| {
            let next = list
                .delegate()
                .stepped_selection(list.selected_index(), down);
            if next != list.selected_index() {
                list.set_selected_index(next, window, cx);
                list.scroll_to_selected_item(window, cx);
            }
        });
        cx.notify();
    }

    /// Enter in the branch search: open the review at the selected row,
    /// if any — the same confirm the list's Enter would emit. Returns
    /// whether a review was opened.
    #[allow(clippy::needless_pass_by_ref_mut)]
    pub fn confirm_search(&mut self, cx: &mut Context<Self>) -> bool {
        let ix = self.list.read(cx).selected_index();
        if let Some(ix) = ix
            && let Some(target) = self.target_at(ix.section, ix.row, cx)
        {
            self.open_review(target, cx);
            return true;
        }
        false
    }
}

/// Apply a pull-request answer to the standing list — the delivery both
/// fetch paths share. The fetch is over whatever it brought: the status
/// bar's entry goes first. Fresh requests swap in and replace the
/// stored list; `Ok(None)` — no GitHub origin, no stored sign-in —
/// clears the rows: a stored list stands only while a sign-in reads
/// with it, and the cache itself remembers (the next sign-in stands
/// the list up at once again). A failed fetch toasts the reason and
/// leaves the rows as they were — a fetch that cannot run does not
/// un-remember; `None` — the worker is gone or the job was dropped —
/// has nothing to apply.
fn apply_pull_outcome(
    screen: &ProjectScreen,
    outcome: Option<Outcome>,
    cx: &mut Context<ProjectScreen>,
) {
    app::busy(screen.weak.as_ref(), app::BUSY_PULL_REQUESTS, None, cx);
    match outcome {
        Some(Outcome::PullRequests(Ok(Some(pulls)))) => {
            screen.apply_pull_requests(&pulls, cx);
            // The fresh list replaces the stored one: the next entry
            // stands up on it at once.
            pr_cache::store(
                pr_cache::default_dir().as_deref(),
                &screen.repo_root,
                &pulls,
            );
        }
        Some(Outcome::PullRequests(Ok(None))) => {
            // The integration does not apply — the rows go. A repo
            // that is no GitHub one never stood any, so the clear is
            // a no-op there; a signed-out repo's stored list falls.
            screen.apply_pull_requests(&[], cx);
        }
        Some(Outcome::PullRequests(Err(err))) => {
            crate::app::toast(screen.weak.as_ref(), Toast::Error, err, cx);
        }
        _ => {}
    }
}

impl ProjectScreen {
    /// The uncommitted-leftovers strip: between the header and the
    /// list — a count of the files `git add -A` would stage, and the
    /// button that runs it. The strip stands only while leftovers do:
    /// staging them empties the count, and the refresh the stage fires
    /// takes the strip down with them.
    fn unstaged_banner(&self, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let count = self.info.unstaged.unwrap_or_default();
        // The handler outlives the render — own the handle.
        let weak = self.weak_self.clone();
        h_flex()
            .flex_none()
            .gap_2()
            .items_center()
            .px_3()
            .py_2()
            .debug_selector(|| "stage-all-strip".to_owned())
            .border_b_1()
            .border_color(cx.theme().border)
            // A faint wash of the warning color: the strip reads as an
            // alert in both themes — the same language the review's
            // outdated banner speaks. The leftovers are real: the
            // staged review would never read them.
            .bg(cx.theme().colors.warning.alpha(0.12))
            .child(
                Icon::new(IconName::TriangleAlert)
                    .size_4()
                    .text_color(cx.theme().warning),
            )
            .child(div().flex_1().text_sm().child(format!(
                "{count} file{} not in the index — untracked and unstaged changes stay out of the staged review.",
                if count == 1 { "" } else { "s" },
            )))
            .child(
                Button::new("stage-all")
                    .warning()
                    .small()
                    .icon(IconName::Plus)
                    .label("Stage all")
                    .tooltip("Run git add -A: stage every uncommitted change so the staged review reads it")
                    .on_click(move |_, _, cx| {
                        entity::with_weak(weak.as_ref(), cx, Self::stage_all);
                    }),
            )
            .into_any_element()
    }
}

impl Render for ProjectScreen {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let folder_name = entity::display_name(&self.folder);

        v_flex()
            .size_full()
            .p_4()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_none()
                    .child(Icon::new(IconName::Folder).size_5())
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::MEDIUM)
                            .text_ellipsis()
                            .child(folder_name),
                    ),
            )
            // The uncommitted-leftovers strip: files sit outside the
            // index — unstaged edits, deletions, untracked files —
            // that the staged review would never read. It stands only
            // while leftovers do.
            .when(self.info.unstaged.is_some_and(|count| count > 0), |this| {
                this.child(self.unstaged_banner(cx))
            })
            // The search input lives in the root's topbar now, over the
            // same `search` state this screen filters by.
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(List::new(&self.list)),
            )
    }
}

// ----------------------------------------------------------------------
// The picker delegate
// ----------------------------------------------------------------------

/// One branch-ish row's data: a local branch or a remote-tracking ref.
struct BranchRow {
    name: String,
    current: bool,
    /// The comparison base as a display name (`main`), when it resolved:
    /// every row shows what it is reviewed against.
    base: Option<String>,
    /// The default branch itself: disabled — it is the comparison base,
    /// and a diff against itself carries no committed changes.
    disabled: bool,
}

/// One pull-request row's data: the request itself, plus the lowercased
/// label, author, and head branch the search matches it against.
struct PrRow {
    pr: PullRequest,
    search: String,
}

/// The picker list's delegate: section 0 carries the staged row
/// (the section hides itself when the tree is clean), section 1 the local
/// branches, section 2 the remote-tracking refs (hidden without remotes),
/// section 3 the open pull requests of the project's GitHub origin
/// (hidden when the integration does not apply or the fetch has not
/// landed). Filtering lives here (`perform_search`); rows carry their own
/// click handler back into the screen.
struct PickerDelegate {
    weak: Option<WeakEntity<ProjectScreen>>,
    /// `None` when the tree is clean — the row never draws.
    working_tree: Option<WorkingTreeStats>,
    /// The checked-out branch, for the row's `on main` label.
    current: Option<String>,
    branches: Vec<BranchRow>,
    /// Remote-tracking refs without a local twin (the listing hides the
    /// mirrors): never the checkout, never disabled — reviewing one is
    /// always meaningful.
    remote_branches: Vec<BranchRow>,
    /// The open pull requests of the GitHub origin, newest first —
    /// empty when the integration does not apply (no GitHub origin, no
    /// stored sign-in) or the fetch has not landed.
    pull_requests: Vec<PrRow>,
    /// The query the search still holds: a row update re-filters with it,
    /// so the picker shows what the reviewer asked to see across every
    /// refresh.
    query: String,
    /// Indices into each section surviving the current query. Section
    /// 0 holds its single row's index while it shows.
    filtered: [Vec<usize>; 4],
    selected: Option<(usize, usize)>,
}

/// The local branch rows of a worker answer: the worker sorts the
/// branches and the order stands; every branch compares against the same
/// resolved base, and the default branch itself is the base — disabled,
/// a diff against itself carries no committed changes.
fn branch_rows(info: &ProjectInfo) -> Vec<BranchRow> {
    info.branches
        .iter()
        .map(|name| BranchRow {
            name: name.clone(),
            current: Some(name.as_str()) == info.current.as_deref(),
            base: info.default_branch.clone(),
            disabled: Some(name.as_str()) == info.default_branch.as_deref(),
        })
        .collect()
}

/// The remote-tracking rows of a worker answer: a remote ref is never the
/// checkout — no tag, and no disabled row; reviewing one is always
/// meaningful.
fn remote_rows(info: &ProjectInfo) -> Vec<BranchRow> {
    info.remote_branches
        .iter()
        .map(|name| BranchRow {
            name: name.clone(),
            current: false,
            disabled: false,
            base: info.default_branch.clone(),
        })
        .collect()
}

/// What a picker row shows of a pull request: the number and title in
/// the label, the author, the fork flag and the repository or branch
/// the head rides in, and the base. The head SHA and the activity stamp
/// are the watcher's business, not the row's — a list differing only in
/// them shows the same rows.
#[derive(PartialEq, Eq)]
struct RowIdentity {
    number: u64,
    title: String,
    author: String,
    head_repo: Option<String>,
    head_ref: String,
    base_ref: String,
    fork: bool,
}

fn row_identity(pr: &PullRequest) -> RowIdentity {
    RowIdentity {
        number: pr.number,
        title: pr.title.clone(),
        author: pr.author.clone(),
        head_repo: pr.head_repo.clone(),
        head_ref: pr.head_ref.clone(),
        base_ref: pr.base_ref.clone(),
        fork: pr.fork,
    }
}

/// The pull-request rows of a worker answer: the label, the author, and
/// the head branch ride the row; the search text is their lowercased
/// join — the blank parts dropped, so a query never straddles a gap
/// the row does not have.
fn pr_rows(pulls: &[PullRequest]) -> Vec<PrRow> {
    pulls
        .iter()
        .map(|pr| {
            let mut search = pr.label();
            for part in [&pr.author, &pr.head_ref] {
                if !part.is_empty() {
                    search.push(' ');
                    search.push_str(part);
                }
            }
            PrRow {
                search: search.to_lowercase(),
                pr: pr.clone(),
            }
        })
        .collect()
}

impl PickerDelegate {
    fn new(weak: Option<WeakEntity<ProjectScreen>>, info: &ProjectInfo) -> Self {
        let mut delegate = Self {
            weak,
            working_tree: info.working_tree.clone(),
            current: info.current.clone(),
            branches: branch_rows(info),
            remote_branches: remote_rows(info),
            pull_requests: Vec::new(),
            query: String::new(),
            filtered: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            selected: None,
        };
        // The initial filter: nothing queried, every section whole.
        delegate.apply_query("");
        delegate
    }

    /// Swap the rows under a standing list: the branches, remote refs,
    /// markers and stats a fresh worker answer carries, then a re-filter
    /// with the query the search still holds. The selection goes — the
    /// rows it pointed at may be gone or moved.
    fn update_info(&mut self, info: &ProjectInfo) {
        self.branches = branch_rows(info);
        self.remote_branches = remote_rows(info);
        self.current.clone_from(&info.current);
        self.working_tree.clone_from(&info.working_tree);
        let query = self.query.clone();
        self.apply_query(&query);
    }

    /// Swap the pull-request rows under a standing list: a fresh
    /// worker answer's requests, then a re-filter with the query the
    /// search still holds — the git rows stand as they were. The
    /// selection goes with the rows: the row it pointed at may be gone
    /// or moved.
    fn update_pull_requests(&mut self, pulls: &[PullRequest]) {
        self.pull_requests = pr_rows(pulls);
        let query = self.query.clone();
        self.apply_query(&query);
    }

    /// Whether a fresh pull-request list would show different rows than
    /// the standing ones: what every row shows — the [`RowIdentity`]s
    /// — compared in order. A list differing only in the head SHA or
    /// the activity stamp carries the same rows.
    fn pull_requests_differ(&self, pulls: &[PullRequest]) -> bool {
        let displayed = self
            .pull_requests
            .iter()
            .map(|row| row_identity(&row.pr))
            .collect::<Vec<_>>();
        displayed != pulls.iter().map(row_identity).collect::<Vec<_>>()
    }

    /// Refilter every section against the lowercased query — the search's
    /// whole job. The selection resets: the old row may be gone.
    fn apply_query(&mut self, query: &str) {
        // The standing query: a row update re-filters with it.
        query.clone_into(&mut self.query);
        let uncommitted_shows =
            self.working_tree.is_some() && (query.is_empty() || STAGED_LABEL.contains(query));
        self.filtered[0] = if uncommitted_shows { vec![0] } else { vec![] };
        for (section, rows) in [(1, &self.branches), (2, &self.remote_branches)] {
            self.filtered[section] = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| query.is_empty() || row.name.to_lowercase().contains(query))
                .map(|(ix, _)| ix)
                .collect();
        }
        // The pull-request rows match their label, author, and head
        // branch — the search text `pr_rows` builds.
        self.filtered[3] = self
            .pull_requests
            .iter()
            .enumerate()
            .filter(|(_, row)| query.is_empty() || row.search.contains(query))
            .map(|(ix, _)| ix)
            .collect();
        self.selected = None;
    }

    /// The uncommitted row's detail text: `on main · 2 files · +4 −1` —
    /// the branch when there is one, the file count always, the line
    /// stats only when non-zero (an untracked-only tree adds no lines).
    fn working_tree_detail(&self) -> String {
        let Some(stats) = &self.working_tree else {
            return String::new();
        };
        let mut parts: Vec<String> = Vec::new();
        if let Some(branch) = &self.current {
            parts.push(format!("on {branch}"));
        }
        parts.push(format!(
            "{} file{}",
            stats.files,
            if stats.files == 1 { "" } else { "s" }
        ));
        if stats.added + stats.deleted > 0 {
            parts.push(format!("+{} −{}", stats.added, stats.deleted));
        }
        parts.join(" · ")
    }

    /// The review target at filtered row `row` of section `section`, if
    /// any — the disabled default-branch row has none. Remote refs are
    /// always reviewable; so are pull requests.
    fn target_at(&self, section: usize, row: usize) -> Option<ReviewTarget> {
        match section {
            0 => self.filtered[0].get(row).map(|_| ReviewTarget::WorkingTree),
            1 => self.filtered[1].get(row).and_then(|&ix| {
                let branch = &self.branches[ix];
                (!branch.disabled).then(|| ReviewTarget::Branch {
                    branch: branch.name.clone(),
                })
            }),
            2 => self.filtered[2].get(row).map(|&ix| ReviewTarget::Branch {
                branch: self.remote_branches[ix].name.clone(),
            }),
            3 => self.filtered[3].get(row).map(|&ix| {
                let pr = &self.pull_requests[ix].pr;
                ReviewTarget::PullRequest {
                    number: pr.number,
                    title: pr.title.clone(),
                    base: pr.base_ref.clone(),
                }
            }),
            _ => None,
        }
    }

    /// The screen's handle, set by the screen right after construction —
    /// the list entity exists before the screen entity does.
    fn set_weak(&mut self, weak: WeakEntity<ProjectScreen>) {
        self.weak = Some(weak);
    }

    /// One arrow-key step over the filtered rows, in section order:
    /// `current` moves one row down (`down`) or up, clamped at both
    /// ends — an empty filter has no selection, and a selectionless
    /// list lands on the first row. Disabled rows count: the list's own
    /// arrow navigation steps over them too.
    fn stepped_selection(&self, current: Option<IndexPath>, down: bool) -> Option<IndexPath> {
        let rows: Vec<IndexPath> = (0..4)
            .flat_map(|section| {
                (0..self.filtered[section].len())
                    .map(move |row| IndexPath::new(row).section(section))
            })
            .collect();
        if rows.is_empty() {
            return None;
        }
        let Some(current) = current else {
            return Some(rows[0]);
        };
        let Some(pos) = rows.iter().position(|&ix| ix == current) else {
            return Some(rows[0]);
        };
        let pos = if down {
            (pos + 1).min(rows.len() - 1)
        } else {
            pos.saturating_sub(1)
        };
        Some(rows[pos])
    }

    /// The uncommitted row: the label plus its detail text. A clean tree
    /// hides the section entirely — the `?` is that guard.
    fn render_uncommitted_row(&self, row: usize, muted: gpui_kit::Hsla) -> Option<ListItem> {
        self.working_tree.as_ref()?;
        let detail = self.working_tree_detail();
        let weak = self.weak.clone();
        Some(
            ListItem::new(("staged", row))
                .h_8()
                .selected(self.selected == Some((0, row)))
                .accessibility_label(STAGED_LABEL)
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .overflow_hidden()
                        .child(div().text_ellipsis().child(STAGED_LABEL))
                        .child(
                            div()
                                .text_sm()
                                .text_ellipsis()
                                .text_color(muted)
                                .child(detail),
                        ),
                )
                .on_click(move |_, _, cx| {
                    entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                        screen.open_review(ReviewTarget::WorkingTree, cx);
                    });
                }),
        )
    }

    /// A branch-ish row: the name, the green `current` tag when checked
    /// out, and the base it compares against. A disabled row carries no
    /// click — the component renders it muted and suppresses the click;
    /// there is nothing to review.
    fn render_ref_row(
        &self,
        section: usize,
        kind: &'static str,
        display_row: usize,
        row: &BranchRow,
        muted: gpui_kit::Hsla,
    ) -> ListItem {
        let name = row.name.clone();
        let weak = self.weak.clone();
        // The disabled row carries no click: there is nothing to review.
        let target = (!row.disabled).then(|| ReviewTarget::Branch {
            branch: name.clone(),
        });

        let mut item = ListItem::new((kind, display_row))
            .h_8()
            .selected(self.selected == Some((section, display_row)))
            .disabled(row.disabled)
            .accessibility_label(name.clone())
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .overflow_hidden()
                    // The palette color is explicit, so the chip stays
                    // readable in both themes regardless of semantic-color
                    // setup.
                    .child(div().text_ellipsis().child(name))
                    .when(row.current, |this| {
                        this.child(Tag::color(ColorName::Green).small().child("current"))
                    })
                    .when_some(row.base.as_ref(), |this, base| {
                        this.child(
                            div()
                                .text_sm()
                                .text_ellipsis()
                                .text_color(muted)
                                .child(format!("→ {base}")),
                        )
                    }),
            );
        if let Some(target) = target {
            item = item.on_click(move |_, _, cx| {
                // The handler is called many times: clone per call.
                let target = target.clone();
                entity::with_weak(weak.as_ref(), cx, move |screen, cx| {
                    screen.open_review(target, cx);
                });
            });
        }
        item
    }

    /// A pull-request row: the `#123 title` label, a `fork` tag when
    /// the commits live in a fork, and the author and head it rides in
    /// muted. The click reviews the request like any branch.
    fn render_pr_row(&self, display_row: usize, row: &PrRow, muted: gpui_kit::Hsla) -> ListItem {
        let pr = &row.pr;
        let label = pr.label();
        let weak = self.weak.clone();
        let target = ReviewTarget::PullRequest {
            number: pr.number,
            title: pr.title.clone(),
            base: pr.base_ref.clone(),
        };

        // The muted detail: the author, where the commits live — the
        // fork's repository for a fork PR, the head branch otherwise —
        // and the base the request merges into.
        let mut detail: Vec<String> = Vec::new();
        if !pr.author.is_empty() {
            detail.push(format!("by {}", pr.author));
        }
        match (pr.fork, pr.head_repo.as_deref()) {
            (true, Some(head_repo)) => detail.push(format!("from {head_repo}")),
            (true, None) => detail.push("from a fork".to_owned()),
            (false, _) => {
                if !pr.head_ref.is_empty() {
                    detail.push(pr.head_ref.clone());
                }
            }
        }
        if !pr.base_ref.is_empty() {
            detail.push(format!("→ {}", pr.base_ref));
        }

        let mut item = ListItem::new(("pull-request", display_row))
            .h_8()
            .selected(self.selected == Some((3, display_row)))
            .accessibility_label(label.clone())
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .overflow_hidden()
                    .child(div().text_ellipsis().child(label))
                    .when(pr.fork, |this| {
                        this.child(Tag::color(ColorName::Purple).small().child("fork"))
                    })
                    .when(!detail.is_empty(), |this| {
                        this.child(
                            div()
                                .text_sm()
                                .text_ellipsis()
                                .text_color(muted)
                                .child(detail.join(" · ")),
                        )
                    }),
            );
        item = item.on_click(move |_, _, cx| {
            // The handler is called many times: clone per call.
            let target = target.clone();
            entity::with_weak(weak.as_ref(), cx, move |screen, cx| {
                screen.open_review(target, cx);
            });
        });
        item
    }
}

impl ListDelegate for PickerDelegate {
    type Item = ListItem;

    /// Instant filtering: case-insensitive substring over the row labels
    /// and branch names.
    fn perform_search(
        &mut self,
        query: &str,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) -> Task<()> {
        self.apply_query(&query.to_lowercase());
        Task::ready(())
    }

    fn sections_count(&self, _cx: &gpui_kit::App) -> usize {
        4
    }

    fn items_count(&self, section: usize, _cx: &gpui_kit::App) -> usize {
        self.filtered.get(section).map_or(0, Vec::len)
    }

    fn render_section_header(
        &mut self,
        section: usize,
        _window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<impl IntoElement> {
        let label = match section {
            0 => "Staged",
            1 => "Branches",
            2 => "Remote",
            _ => "Pull Requests",
        };
        Some(
            div()
                .px_1()
                .py_1()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<ListItem> {
        let muted = cx.theme().muted_foreground;
        match ix.section {
            0 => self.render_uncommitted_row(ix.row, muted),
            1 => {
                let &row_ix = self.filtered[1].get(ix.row)?;
                Some(self.render_ref_row(1, "branch", ix.row, &self.branches[row_ix], muted))
            }
            2 => {
                let &row_ix = self.filtered[2].get(ix.row)?;
                Some(self.render_ref_row(2, "remote", ix.row, &self.remote_branches[row_ix], muted))
            }
            3 => {
                let &row_ix = self.filtered[3].get(ix.row)?;
                Some(self.render_pr_row(ix.row, &self.pull_requests[row_ix], muted))
            }
            _ => None,
        }
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) {
        self.selected = ix.map(|ix| (ix.section, ix.row));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picker's worth of git state, assembled by hand.
    fn info(
        branches: &[&str],
        current: Option<&str>,
        default_branch: Option<&str>,
        working_tree: Option<WorkingTreeStats>,
        remote_branches: &[&str],
    ) -> ProjectInfo {
        ProjectInfo {
            repo_root: PathBuf::from("."),
            branches: branches.iter().map(ToString::to_string).collect(),
            remote_branches: remote_branches.iter().map(ToString::to_string).collect(),
            current: current.map(str::to_owned),
            default_branch: default_branch.map(str::to_owned),
            working_tree,
            unstaged: None,
            identity: rediff_core::git::GitIdentity::default(),
        }
    }

    fn delegate(
        branches: &[&str],
        current: Option<&str>,
        default_branch: Option<&str>,
        working_tree: Option<WorkingTreeStats>,
        remote_branches: &[&str],
    ) -> PickerDelegate {
        PickerDelegate::new(
            None,
            &info(
                branches,
                current,
                default_branch,
                working_tree,
                remote_branches,
            ),
        )
    }

    #[test]
    fn the_uncommitted_section_hides_with_a_clean_tree() {
        let clean = delegate(&["main"], Some("main"), Some("main"), None, &[]);
        assert_eq!(clean.filtered[0], Vec::<usize>::new());
        assert_eq!(clean.target_at(0, 0), None);

        let dirty = delegate(
            &["main"],
            Some("main"),
            Some("main"),
            Some(WorkingTreeStats {
                files: 2,
                added: 4,
                deleted: 1,
            }),
            &[],
        );
        assert_eq!(dirty.filtered[0], vec![0]);
        assert_eq!(dirty.target_at(0, 0), Some(ReviewTarget::WorkingTree));
    }

    #[test]
    fn the_default_branch_row_is_disabled_and_targetless() {
        let picker = delegate(&["feature", "main"], Some("main"), Some("main"), None, &[]);
        // Rows keep the worker's order: `feature` first, `main` second.
        assert_eq!(
            picker.target_at(1, 0),
            Some(ReviewTarget::Branch {
                branch: "feature".to_owned()
            })
        );
        assert_eq!(picker.target_at(1, 1), None, "the base row has no target");

        // Without a resolved base nothing is disabled.
        let baseless = delegate(&["feature", "main"], Some("main"), None, None, &[]);
        assert!(baseless.target_at(1, 1).is_some());
    }

    #[test]
    fn the_remote_section_reviews_like_any_branch() {
        // The listing already hides refs with a local twin; what
        // reaches the picker reviews like any branch — no tag, never
        // disabled.
        let picker = delegate(
            &["main", "feature"],
            Some("main"),
            Some("main"),
            None,
            &["origin/hotfix", "origin/experimental"],
        );
        // The worker's order stands: rows render as given.
        assert_eq!(picker.filtered[2], vec![0, 1]);
        assert_eq!(
            picker.target_at(2, 0),
            Some(ReviewTarget::Branch {
                branch: "origin/hotfix".to_owned()
            })
        );
        assert_eq!(
            picker.target_at(2, 1),
            Some(ReviewTarget::Branch {
                branch: "origin/experimental".to_owned()
            })
        );
    }

    #[test]
    fn the_remote_section_hides_without_remotes() {
        let picker = delegate(&["main"], Some("main"), Some("main"), None, &[]);
        assert_eq!(picker.filtered[2], Vec::<usize>::new());
        assert_eq!(picker.target_at(2, 0), None);
    }

    #[test]
    fn the_query_filters_the_uncommitted_and_branch_rows() {
        let mut picker = delegate(
            &["feature", "fix/parser"],
            Some("feature"),
            Some("main"),
            Some(WorkingTreeStats {
                files: 1,
                added: 0,
                deleted: 0,
            }),
            &[],
        );
        // The default view shows both sections whole.
        assert_eq!(picker.filtered[0], vec![0]);
        assert_eq!(picker.filtered[1], vec![0, 1]);

        // A branch query drops the staged row and the other branch.
        picker.apply_query("fix");
        assert_eq!(picker.filtered[0], Vec::<usize>::new());
        assert_eq!(picker.filtered[1], vec![1]);

        // The staged row matches its own label.
        picker.apply_query("staged");
        assert_eq!(picker.filtered[0], vec![0]);
        assert_eq!(picker.filtered[1], Vec::<usize>::new());
    }

    #[test]
    fn the_query_filters_the_remote_section_too() {
        let mut picker = delegate(
            &["main"],
            Some("main"),
            Some("main"),
            None,
            &["origin/topic", "origin/fix"],
        );
        // A branch query keeps the matching remote ref only.
        picker.apply_query("fix");
        assert_eq!(picker.filtered[1], Vec::<usize>::new());
        assert_eq!(picker.filtered[2], vec![1]);

        // A remote-only name leaves the local section empty.
        picker.apply_query("origin/topic");
        assert_eq!(picker.filtered[1], Vec::<usize>::new());
        assert_eq!(picker.filtered[2], vec![0]);
    }

    #[test]
    fn update_info_swaps_the_rows_and_keeps_the_query() {
        let mut picker = delegate(&["feature", "main"], Some("main"), Some("main"), None, &[]);
        picker.apply_query("feat");
        picker.selected = Some((1, 0));
        assert_eq!(picker.filtered[1], vec![0]);

        // A fresh answer: `feature` is gone — `feature-x` took its place
        // — and the tree picked up a file.
        let info = info(
            &["feature-x", "main"],
            Some("main"),
            Some("main"),
            Some(WorkingTreeStats {
                files: 1,
                added: 2,
                deleted: 0,
            }),
            &[],
        );
        picker.update_info(&info);

        // The rows swapped…
        assert_eq!(picker.branches[0].name, "feature-x");
        // …the standing query still holds: it picks the new branch out.
        assert_eq!(picker.filtered[1], vec![0]);
        // The markers and stats came with the answer.
        assert_eq!(picker.working_tree_detail(), "on main · 1 file · +2 −0");
        // The selection went with the rows.
        assert_eq!(picker.selected, None);

        // An unchanged answer leaves the picker exactly as it was.
        let before = (picker.filtered.clone(), picker.branches.len());
        picker.update_info(&info);
        assert_eq!((picker.filtered.clone(), picker.branches.len()), before);
    }

    #[test]
    fn arrow_keys_step_through_the_filtered_sections_and_clamp() {
        let mut picker = delegate(
            &["feature", "main"],
            Some("main"),
            Some("main"),
            Some(WorkingTreeStats {
                files: 1,
                added: 0,
                deleted: 0,
            }),
            &["origin/hotfix"],
        );
        // Staged, then both branches, then the remote ref.
        let staged = IndexPath::new(0).section(0);
        let feature = IndexPath::new(0).section(1);
        let main = IndexPath::new(1).section(1);
        let remote = IndexPath::new(0).section(2);
        assert_eq!(picker.stepped_selection(None, true), Some(staged));
        assert_eq!(picker.stepped_selection(Some(staged), true), Some(feature));
        assert_eq!(picker.stepped_selection(Some(feature), true), Some(main));
        assert_eq!(picker.stepped_selection(Some(main), true), Some(remote));
        // The last row clamps; Up walks the same path back.
        assert_eq!(picker.stepped_selection(Some(remote), true), Some(remote));
        assert_eq!(picker.stepped_selection(Some(remote), false), Some(main));
        assert_eq!(picker.stepped_selection(Some(staged), false), Some(staged));

        // A query that keeps one row leaves nowhere to step to.
        picker.apply_query("hotfix");
        assert_eq!(picker.stepped_selection(Some(remote), true), Some(remote));
        assert_eq!(picker.stepped_selection(Some(remote), false), Some(remote));
        // A query with no match has no selection at all.
        picker.apply_query("zzz");
        assert_eq!(picker.stepped_selection(Some(remote), true), None);
    }

    #[test]
    fn the_detail_text_reads_on_branch_files_and_lines() {
        let dirty = delegate(
            &["main"],
            Some("main"),
            Some("main"),
            Some(WorkingTreeStats {
                files: 2,
                added: 4,
                deleted: 1,
            }),
            &[],
        );
        assert_eq!(dirty.working_tree_detail(), "on main · 2 files · +4 −1");

        // One file, no line stats (an untracked-only tree), detached
        // HEAD (no branch to name).
        let quiet = delegate(
            &["main"],
            None,
            Some("main"),
            Some(WorkingTreeStats {
                files: 1,
                added: 0,
                deleted: 0,
            }),
            &[],
        );
        assert_eq!(quiet.working_tree_detail(), "1 file");
    }

    /// A fork pull request for the picker tests: the commits live in
    /// the contributor's fork, merging into `main`.
    fn pr(number: u64, title: &str) -> PullRequest {
        PullRequest {
            number,
            title: title.to_owned(),
            author: "contributor".to_owned(),
            head_repo: Some("contributor/repo".to_owned()),
            head_ref: "feature".to_owned(),
            base_ref: "main".to_owned(),
            fork: true,
            head_sha: None,
            updated_at: String::new(),
        }
    }

    /// A picker with the pull-request rows swapped in.
    fn delegate_with_prs(pulls: &[PullRequest]) -> PickerDelegate {
        let mut picker = delegate(&["main"], Some("main"), Some("main"), None, &[]);
        picker.update_pull_requests(pulls);
        picker
    }

    #[test]
    fn the_pull_request_section_hides_without_requests() {
        let picker = delegate(&["main"], Some("main"), Some("main"), None, &[]);
        assert_eq!(picker.filtered[3], Vec::<usize>::new());
        assert_eq!(picker.target_at(3, 0), None);
    }

    #[test]
    fn the_pull_request_rows_review_like_any_branch() {
        let picker = delegate_with_prs(&[pr(12, "Add a thing"), pr(7, "Fix")]);
        // The worker's order stands: rows render as given.
        assert_eq!(picker.filtered[3], vec![0, 1]);
        assert_eq!(
            picker.target_at(3, 0),
            Some(ReviewTarget::PullRequest {
                number: 12,
                title: "Add a thing".to_owned(),
                base: "main".to_owned(),
            })
        );
        assert_eq!(
            picker.target_at(3, 1),
            Some(ReviewTarget::PullRequest {
                number: 7,
                title: "Fix".to_owned(),
                base: "main".to_owned(),
            })
        );
    }

    #[test]
    fn the_query_filters_the_pull_request_rows() {
        let mut picker = delegate_with_prs(&[pr(12, "Add a thing"), pr(7, "Fix the parser")]);
        // The number and the title both match…
        picker.apply_query("12");
        assert_eq!(picker.filtered[3], vec![0]);
        picker.apply_query("parser");
        assert_eq!(picker.filtered[3], vec![1]);
        // …as does the author.
        picker.apply_query("contributor");
        assert_eq!(picker.filtered[3], vec![0, 1]);
        // A miss leaves the section empty — and the other sections
        // stand as they were.
        picker.apply_query("zzz");
        assert_eq!(picker.filtered[3], Vec::<usize>::new());
    }

    #[test]
    fn update_pull_requests_swaps_the_rows_and_keeps_the_query() {
        let mut picker = delegate_with_prs(&[pr(12, "Add a thing")]);
        picker.apply_query("thing");
        assert_eq!(picker.filtered[3], vec![0]);
        picker.selected = Some((3, 0));

        // A fresh answer: #12 is retitled, #7 joins.
        picker.update_pull_requests(&[pr(12, "Add a different thing"), pr(7, "Fix")]);
        // The standing query still holds: it picks the retitled row out.
        assert_eq!(picker.filtered[3], vec![0]);
        // The selection went with the rows.
        assert_eq!(picker.selected, None);
    }

    #[test]
    fn a_list_differing_only_in_the_watchers_fields_shows_the_same_rows() {
        let standing = pr(12, "Add a thing");
        let picker = delegate_with_prs(std::slice::from_ref(&standing));
        // The same rows with the head and the activity stamp moved —
        // the watcher's business, not the row's: no difference, the
        // standing list (and its selection) undisturbed.
        let mut moved = standing.clone();
        moved.head_sha = Some("abc123".to_owned());
        moved.updated_at = "2026-12-22T23:27:43Z".to_owned();
        assert!(!picker.pull_requests_differ(std::slice::from_ref(&moved)));
        // A retitled request shows a different row.
        let mut retitled = standing.clone();
        retitled.title = "Add a different thing".to_owned();
        assert!(picker.pull_requests_differ(std::slice::from_ref(&retitled)));
        // A request joining the list changes the rows too.
        assert!(
            picker.pull_requests_differ(&[standing.clone(), pr(7, "Fix")]),
            "a fresh request swaps the rows"
        );
        // The very same list differs from nothing.
        assert!(!picker.pull_requests_differ(std::slice::from_ref(&standing)));
    }

    #[test]
    fn arrow_keys_step_into_the_pull_request_section() {
        let mut picker = PickerDelegate::new(
            None,
            &info(&["feature", "main"], Some("main"), Some("main"), None, &[]),
        );
        picker.update_pull_requests(&[pr(12, "Add a thing")]);
        // A clean tree hides the staged row: branches first, then the
        // pull request.
        let feature = IndexPath::new(0).section(1);
        let main = IndexPath::new(1).section(1);
        let pull = IndexPath::new(0).section(3);
        assert_eq!(picker.stepped_selection(None, true), Some(feature));
        assert_eq!(picker.stepped_selection(Some(feature), true), Some(main));
        assert_eq!(picker.stepped_selection(Some(main), true), Some(pull));
        // The last row clamps; Up walks the same path back.
        assert_eq!(picker.stepped_selection(Some(pull), true), Some(pull));
        assert_eq!(picker.stepped_selection(Some(pull), false), Some(main));
    }

    /// Dispatching a pull-request fetch from inside the root's own
    /// update — exactly what opening a project does — must not nest a
    /// second root update. The status bar's entry is the root's to set
    /// (`project_opened` does it directly); the screen's fetch must
    /// stay out of the root entirely, or gpui panics on the reentrant
    /// update.
    #[gpui_kit::test]
    fn the_pull_request_fetch_does_not_nest_into_the_root_update(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let repo = crate::testutil::repo_with_branches();
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));

        let stack = cx.update(|_window, cx| cx.new(|_| NavStackState::new()));
        let worker = worker::spawn();
        let info = ProjectInfo {
            repo_root: repo.path().to_path_buf(),
            ..info(&[], None, None, None, &[])
        };
        let project = cx.update(|window, cx| {
            let window_handle = window.window_handle();
            let weak = app.downgrade();
            cx.new(|cx| {
                ProjectScreen::new(
                    Some(weak),
                    stack.clone(),
                    repo.path().to_path_buf(),
                    &info,
                    window_handle,
                    worker.clone(),
                    window,
                    cx,
                )
            })
        });

        // The worker is a real thread: the fetch's answer wakes the
        // awaiting task from there, and the test scheduler records such
        // a wake as non-determinism unless parking stands allowed — the
        // sanctioned mix of deterministic scheduling and real I/O (the
        // peek tests stand it the same way). Without it the test races
        // the fetch: a reply landing inside the window panics the
        // scheduler, a late one passes.
        cx.cx.dispatcher.allow_parking();
        // The open's nesting: the root is being updated, and the
        // project's fetch is dispatched from inside that update.
        cx.update(|_window, cx| {
            app.update(cx, |_app, cx| {
                project.update(cx, |project, cx| {
                    project.fetch_pull_requests(cx);
                });
            });
        });
        // Reaching here without a panic is half the assertion: the
        // fetch must not have updated the root while it stood. The
        // other half — the fetch left the root's busy state alone —
        // the bar's entry is the root's own to set.
        let busy = cx.update(|_window, cx| app.read(cx).busy.clone());
        assert!(
            busy.is_empty(),
            "the fetch must not reach into the root's busy state: {busy:?}"
        );
    }

    /// Park and draw the window a few times: layout settles over
    /// frames, and a selector's bounds only exist once its row has
    /// been measured and drawn.
    fn settle(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
    }

    /// The stage-all strip stands only while uncommitted leftovers
    /// do: the count reads from the picker's info — a positive count
    /// stands the strip with its button, and the last leftover staged
    /// takes it down.
    #[gpui_kit::test]
    fn the_stage_all_strip_shows_only_with_leftovers(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let repo = crate::testutil::repo_with_branches();
        let stack = cx.new(|_| NavStackState::new());
        let worker = worker::spawn();
        let info = ProjectInfo {
            unstaged: Some(2),
            ..info(&[], None, None, None, &[])
        };
        let repo_path = repo.path().to_path_buf();
        let (screen, cx) = cx.add_window_view(move |window, cx| {
            ProjectScreen::new(
                None,
                stack.clone(),
                repo_path.clone(),
                &info,
                window.window_handle(),
                worker.clone(),
                window,
                cx,
            )
        });
        settle(cx);
        assert!(
            cx.debug_bounds("stage-all-strip").is_some(),
            "the strip stands while leftovers do"
        );

        // The leftovers staged away: the count falls to zero — the
        // strip falls with it.
        screen.update(cx, |screen, cx| {
            screen.info.unstaged = Some(0);
            cx.notify();
        });
        settle(cx);
        assert!(
            cx.debug_bounds("stage-all-strip").is_none(),
            "a clean index hides the strip"
        );
    }
}
