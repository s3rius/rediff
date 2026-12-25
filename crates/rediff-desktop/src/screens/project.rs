//! The Project screen: the opened folder, its picker list and search
//! input, the refresh flow when the view is re-entered, the repo watcher
//! that keeps the list current while the view shows, and starting a
//! review — a row click or Enter pushes the review page over this one.
//!
//! The picker is a `ListState` driven by [`PickerDelegate`], split into
//! three tabs — the open pull requests of the project's GitHub origin,
//! the local branches, and the remote-tracking refs without a local
//! twin. A tab whose source cannot apply hides (no GitHub integration,
//! no remote refs); the staged row stands pinned above the bar while
//! the tree carries uncommitted changes. One search query filters the
//! active tab's rows and follows the reviewer across tabs.

use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, Focusable as _, FontWeight, IntoElement,
    Render, Subscription, Task, WeakEntity, Window,
    base::{NavMotion, NavStackState},
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, IndexPath, Sizable as _,
        button::{Button, ButtonVariants as _},
        diff::DiffMode,
        h_flex,
        input::{InputEvent, InputState},
        list::{List, ListDelegate, ListEvent, ListItem, ListState},
        tab::{Tab, TabBar},
        tag::Tag,
        theme::ColorName,
        v_flex,
    },
    div,
    prelude::*,
};

use rediff_core::{
    git::WorkingTreeStats,
    github::{PullRequest, ReviewDecision},
};

use crate::{
    activity::{self, Activity},
    app::{RediffApp, Toast},
    cache,
    comments::Reviewer,
    dispatch, entity,
    screens::review::ReviewScreen,
    settings::DiffModePref,
    ui,
    watcher::{self, Watcher},
    worker::{self, Outcome, ProjectInfo, ReviewTarget, WorkerHandle},
};

/// The uncommitted row's label — and the text the search matches it
/// against.
const STAGED_LABEL: &str = "staged changes";

/// The picker's tabs: the review sources the list splits into. The bar
/// lays them out in this order; a tab whose source cannot apply hides.
/// Reachable crate-wide (the `screens` module is private): the root's
/// command palette switches the standing tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ProjectTab {
    /// The open pull requests of the project's GitHub origin.
    #[default]
    PullRequests,
    /// The repository's local branches.
    Local,
    /// The remote-tracking refs without a local twin.
    Remote,
}

impl ProjectTab {
    /// The tabs in bar order.
    const ALL: [Self; 3] = [Self::PullRequests, Self::Local, Self::Remote];

    /// The tab's label on the bar.
    const fn label(self) -> &'static str {
        match self {
            Self::PullRequests => "Pull Requests",
            Self::Local => "Local Branches",
            Self::Remote => "Remote Branches",
        }
    }
}

/// What the keyboard selection stands on: the pinned staged row — which
/// stands outside the list — or a filtered row of the active tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickerSelection {
    Staged,
    Row(usize),
}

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
    /// The app's PR watcher: its fresh-list news stands the picker's
    /// rows up, and the review pages raised from here ride its events
    /// too. `None` in a harness without a root.
    watcher: Option<Entity<Watcher>>,
    /// Stamps every dispatched job; superseded results are ignored.
    generation: u64,
    /// A stage-all (`git add -A`) is in flight: the strip's button
    /// stands down, and a second click cannot queue a duplicate job —
    /// a superseded job's dropped reply would surface as a spurious
    /// "job lost" complaint.
    staging: bool,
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
        watcher: Option<Entity<Watcher>>,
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
        if let Some(cached) =
            cache::pr::lookup(cache::pr::default_dir().as_deref(), &info.repo_root)
        {
            tracing::debug!(
                "the pull-request cache stood up for {} — the fresh fetch replaces it in the background",
                info.repo_root.display()
            );
            delegate.update_pull_requests(&cached, true);
        } else {
            tracing::debug!(
                "the pull-request cache holds nothing for {} — the list waits for the fetch",
                info.repo_root.display()
            );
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
        let subs = Self::wire(cx, &search, &list, watcher.as_ref());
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
            watcher,
            generation: 0,
            staging: false,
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
            .is_some_and(|review| review.update(cx, |r, _| r.loading() && r.target == target));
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
                self.watcher.clone(),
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
    /// are handled by the rows themselves. The watcher's fresh-list
    /// news stands the picker's rows up on its landing.
    fn wire(
        cx: &mut Context<Self>,
        search: &Entity<InputState>,
        list: &Entity<ListState<PickerDelegate>>,
        watcher: Option<&Entity<Watcher>>,
    ) -> Vec<Subscription> {
        let search_sub = cx.subscribe(search, |screen, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                screen.on_search_changed(&input, cx);
            }
        });
        let list_sub = cx.subscribe(list, |screen, _list, ev: &ListEvent, cx| {
            if let ListEvent::Confirm(ix) = ev
                && let Some(target) = screen.target_at(ix.row, cx)
            {
                screen.open_review(target, cx);
            }
        });
        let mut subs = vec![search_sub, list_sub];
        if let Some(watcher) = watcher {
            let watcher_sub = cx.subscribe(watcher, |screen, _watcher, ev: &watcher::Event, cx| {
                screen.on_watch_event(ev, cx);
            });
            subs.push(watcher_sub);
        }
        subs
    }

    /// The watcher's news as the screen's own: the fresh list stands
    /// the picker's rows up — and the cache with it. The rows swap only
    /// when what they show moved: a list differing only in the head or
    /// the activity stamp leaves the picker — and its selection —
    /// undisturbed.
    fn on_watch_event(&self, ev: &watcher::Event, cx: &mut Context<Self>) {
        let watcher::Event::Fetched(pulls) = ev else {
            return;
        };
        if self.apply_pulled_requests(pulls, cx) {
            // The fresh list stands in the cache too: the next entry
            // stands up on it at once.
            cache::pr::store(cache::pr::default_dir().as_deref(), self.repo_root(), pulls);
            tracing::debug!(
                "the pull-request cache stands the fresh list for {} — the next entry renders it at once",
                self.repo_root().display()
            );
        }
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
    pub(crate) fn stage_all(&mut self, cx: &mut Context<Self>) {
        self.stage_leftovers(false, cx);
    }

    /// The command palette's entry: stage the leftovers **and** stand
    /// the staged review up once the stage lands — reviewing is the
    /// point of staging, so the entry carries the whole workflow.
    /// Nothing left to stage? The review opens as it is: changes
    /// already standing in the index are worth opening on their own.
    /// A failed stage opens nothing: the toast names the trouble.
    pub(crate) fn stage_all_and_open_review(&mut self, cx: &mut Context<Self>) {
        if self.unstaged_count().is_some_and(|count| count > 0) {
            self.stage_leftovers(true, cx);
        } else {
            self.open_review(ReviewTarget::WorkingTree, cx);
        }
    }

    /// Send the leftovers to the worker as `git add -A`. When
    /// `then_open_review` stands, the staged review rises with the
    /// stage's success — the strip's button stages alone, the palette's
    /// entry carries the review along. The status bar's entry stands
    /// from the click through the answer.
    fn stage_leftovers(&mut self, then_open_review: bool, cx: &mut Context<Self>) {
        // One stage at a time: a second click while one runs stands
        // down with the button — see [`staging`](Self::staging).
        if self.staging {
            return;
        }
        self.staging = true;
        let repo = self.repo_root.clone();
        let count = self.info.unstaged.unwrap_or_default();
        let (tx, rx) = futures::channel::oneshot::channel();
        let weak_root = self.weak.clone();
        let handle = self.worker.clone();
        dispatch::cross(
            cx,
            self,
            weak_root.as_ref(),
            &handle,
            worker::Job::StageAll { repo, reply: tx },
            rx,
            dispatch::Crossing {
                bar: Some((Activity::StageAll, "Staging changes…".to_owned())),
                on_gone: Some(Rc::new(|screen: &mut Self, cx| {
                    screen.staging = false;
                    crate::app::toast(
                        screen.weak.as_ref(),
                        Toast::Error,
                        "the review worker is gone — restart the app",
                        cx,
                    );
                })),
                on_outcome: Rc::new(move |screen: &mut Self, outcome, cx| {
                    screen.staging = false;
                    match outcome {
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
                            if then_open_review {
                                screen.open_review(ReviewTarget::WorkingTree, cx);
                            }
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
                    }
                }),
            },
        );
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
    /// answer lands in the picker's Pull Requests tab; `Ok(None)` —
    /// no GitHub origin or no stored sign-in — clears the rows and
    /// takes the tab down (a failed fetch, by contrast, leaves them as
    /// they stand), while an error toasts the reason. Returns whether
    /// the job went out: the caller stands the status bar's entry up
    /// when it did — this method runs while the project opens, inside
    /// the root's own update, and updating the root from here would
    /// nest into the very update that is standing.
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

    /// The repository root the screen was opened at — the PR watcher's
    /// tick asks the root for it to fetch the project's pull requests
    /// on its own cadence.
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
        // The watcher's forward only ever stands on a fresh
        // `Ok(Some)` fetch: the integration applies.
        self.apply_pull_requests(pulls, true, cx);
        true
    }

    /// Apply a fresh pull-request answer to the standing list: the
    /// delegate's rows swap in place, the Pull Requests tab's
    /// visibility stands on `applicable`, and the rows re-filter with
    /// the standing query. The selection goes with the rows — the row
    /// it pointed at may be gone or moved.
    fn apply_pull_requests(&self, pulls: &[PullRequest], applicable: bool, cx: &mut Context<Self>) {
        let list = self.list.clone();
        list.update(cx, |list, cx| {
            list.delegate_mut().update_pull_requests(pulls, applicable);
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
        // The pinned staged row's visibility rides the query (a miss
        // hides it) — and the strip stands in the screen's render, not
        // the list's: the screen re-renders with the new query.
        cx.notify();
    }

    /// The review target at filtered row `row` of the active tab, if
    /// any.
    fn target_at(&self, row: usize, cx: &gpui_kit::App) -> Option<ReviewTarget> {
        self.list.read(cx).delegate().target_at(row)
    }

    /// The tab bar's click — and the command palette's entry: stand the
    /// picked tab up, the list swaps to its rows, re-filtered with the
    /// query the search still holds, and the selection goes with the
    /// rows. A no-op when the bar already shows the tab. The window
    /// rides the caller: the list's own selection index — the one its
    /// row highlight reads — drops with the rows, and dropping it needs
    /// the window at hand (a `window_handle.update` from inside event
    /// dispatch would re-enter the window's own update).
    pub(crate) fn set_active_tab(
        &self,
        tab: ProjectTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let list = self.list.clone();
        let swapped = list.update(cx, |list, cx| {
            if list.delegate().active == tab {
                return false;
            }
            list.delegate_mut().active = tab;
            list.delegate_mut().selection = None;
            list.set_selected_index(None, window, cx);
            cx.notify();
            true
        });
        if swapped {
            cx.notify();
        }
    }

    /// The leftovers count the strip reads: what `git add -A` would
    /// stage. Crate-visible: the command palette's stage-all entry
    /// reads it too — leftovers standing, it stages and opens; none,
    /// it opens the review as it is.
    pub(crate) const fn unstaged_count(&self) -> Option<usize> {
        self.info.unstaged
    }

    /// Whether the index carries staged changes: the picker's pinned
    /// row reads the same state (`working_tree` stands `None` on a
    /// clean index only). Crate-visible: the command palette's
    /// stage-all entry stands by it as well — nothing staged and no
    /// leftovers leaves the entry nothing to do, and it stands down.
    pub(crate) const fn has_staged_changes(&self) -> bool {
        self.info.working_tree.is_some()
    }

    /// Test-only: the tab the picker stands on, for tests asserting a
    /// tab switch.
    #[cfg(test)]
    pub(crate) fn active_tab(&self, cx: &gpui_kit::App) -> ProjectTab {
        self.list.read(cx).delegate().active
    }

    /// An arrow key in the branch search: step the selection one stop
    /// down (`down`) or up — the pinned staged row first (when it
    /// stands), then the active tab's filtered rows — clamped at both
    /// ends. The walk stays inside the tab: switching tabs is the bar's
    /// job, not the arrows'. The search selects the first match on the
    /// last keystroke — and a step from no selection lands on the first
    /// stop — so this usually only moves it; the list itself never
    /// takes focus.
    // The `&mut Window` / `&mut Context` are forwarded to the list
    // entity's own methods, which take them mutably — the same
    // false positive `focus_search` carries.
    #[allow(clippy::needless_pass_by_ref_mut)]
    pub fn navigate_search(&self, down: bool, window: &mut Window, cx: &mut Context<Self>) {
        let list = self.list.clone();
        list.update(cx, |list, cx| {
            let current = list.delegate().selection;
            let next = list.delegate().stepped_selection(current, down);
            if next == current {
                return;
            }
            match next {
                // The staged row stands outside the list: the delegate
                // carries the selection, the list's own index drops.
                Some(PickerSelection::Staged) => {
                    list.set_selected_index(None, window, cx);
                    list.delegate_mut().selection = Some(PickerSelection::Staged);
                }
                Some(PickerSelection::Row(row)) => {
                    list.set_selected_index(Some(IndexPath::new(row).section(0)), window, cx);
                }
                None => {
                    list.set_selected_index(None, window, cx);
                }
            }
        });
        cx.notify();
    }

    /// Enter in the branch search: open the review at the selection —
    /// the staged row or the active tab's selected row, if any — the
    /// same confirm the list's Enter would emit. Returns whether a
    /// review was opened.
    #[allow(clippy::needless_pass_by_ref_mut)]
    pub fn confirm_search(&mut self, cx: &mut Context<Self>) -> bool {
        let selection = self.list.read(cx).delegate().selection;
        let target = match selection {
            Some(PickerSelection::Staged) => Some(ReviewTarget::WorkingTree),
            Some(PickerSelection::Row(row)) => self.target_at(row, cx),
            None => None,
        };
        if let Some(target) = target {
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
    activity::clear(screen.weak.as_ref(), Activity::PullRequests, cx);
    match outcome {
        Some(Outcome::PullRequests(Ok(Some(pulls)))) => {
            screen.apply_pull_requests(&pulls, true, cx);
            // The fresh list replaces the stored one: the next entry
            // stands up on it at once.
            cache::pr::store(
                cache::pr::default_dir().as_deref(),
                &screen.repo_root,
                &pulls,
            );
            tracing::debug!(
                "the pull-request cache stands the fresh list for {} — the next entry renders it at once",
                screen.repo_root.display()
            );
        }
        Some(Outcome::PullRequests(Ok(None))) => {
            // The integration does not apply — the rows go and the tab
            // falls with them. A repo that is no GitHub one never stood
            // any, so the clear is a no-op there; a signed-out repo's
            // stored list falls.
            screen.apply_pull_requests(&[], false, cx);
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
        ui::banner::warning(
            format!(
                "{count} file{} not in the index — untracked and unstaged changes stay out of the staged review.",
                if count == 1 { "" } else { "s" },
            ),
            cx,
        )
        .debug_selector(|| "stage-all-strip".to_owned())
        .child(
            Button::new("stage-all")
                .warning()
                .small()
                .icon(IconName::Plus)
                .label(if self.staging { "Staging…" } else { "Stage all" })
                .disabled(self.staging)
                .tooltip("Run git add -A: stage every uncommitted change so the staged review reads it")
                .on_click(move |_, _, cx| {
                    entity::with_weak(weak.as_ref(), cx, Self::stage_all);
                }),
        )
        .into_any_element()
    }

    /// The pinned staged row: the picker's own row language — the label
    /// and its detail — standing above the tab bar. A click opens the
    /// staged review like any row; the selection highlight rides the
    /// keyboard walk ([`PickerSelection::Staged`]).
    fn staged_strip(&self, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let list = self.list.read(cx);
        let detail = list.delegate().working_tree_detail();
        let selected = list.delegate().selection == Some(PickerSelection::Staged);
        // The handler outlives the render — own the handle.
        let weak = self.weak_self.clone();
        ListItem::new("staged-strip")
            .h_8()
            .selected(selected)
            .debug_selector(|| "staged-strip".to_owned())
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
                            .text_color(cx.theme().muted_foreground)
                            .child(detail),
                    ),
            )
            .on_click(move |_, _, cx| {
                entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                    screen.open_review(ReviewTarget::WorkingTree, cx);
                });
            })
            .into_any_element()
    }

    /// The picker's tab bar: one tab per review source, in the order
    /// [`ProjectTab::ALL`] lays them out, the standing one marked. A
    /// click stands the picked tab up — the list swaps to its rows and
    /// the search query filters them.
    fn tab_bar(&self, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let list = self.list.read(cx);
        let tabs = list.delegate().visible_tabs();
        let selected = tabs
            .iter()
            .position(|&tab| tab == list.delegate().active)
            .unwrap_or(0);
        // The click handler outlives the render — own the handle, and
        // the tab the clicked index stood on at render time.
        let weak = self.weak_self.clone();
        let tabs_for_click = tabs.clone();
        div()
            .flex_none()
            .debug_selector(|| "project-tabs".to_owned())
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                TabBar::new("project-tab-bar")
                    .underline()
                    .selected_index(selected)
                    .on_click(move |ix, window, cx| {
                        let Some(tab) = tabs_for_click.get(*ix).copied() else {
                            return;
                        };
                        // The screen's entity, upgraded by hand: the
                        // tab stands up with the window the click
                        // carries — see [`ProjectScreen::set_active_tab`].
                        if let Some(screen) = weak.as_ref().and_then(WeakEntity::upgrade) {
                            screen.update(cx, |screen, cx| {
                                screen.set_active_tab(tab, window, cx);
                            });
                        }
                    })
                    .children(tabs.iter().map(|tab| Tab::new().label(tab.label()))),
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
            // The staged row, pinned above the tab bar: it is no
            // branch of the repo, it stands outside the picker's tabs.
            .when(self.list.read(cx).delegate().staged_visible(), |this| {
                this.child(self.staged_strip(cx))
            })
            // The picker's tabs — one per review source; a tab whose
            // source cannot apply hides with it.
            .child(self.tab_bar(cx))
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

/// The picker list's delegate: one section carrying the active tab's
/// filtered rows — the tabs stand above the list, not in it. The staged
/// row stands pinned above the bar (`staged_visible`), outside the
/// list. Filtering lives here (`perform_search`); rows carry their own
/// click handler back into the screen.
struct PickerDelegate {
    weak: Option<WeakEntity<ProjectScreen>>,
    /// `None` when the tree is clean — the pinned row never draws.
    working_tree: Option<WorkingTreeStats>,
    /// The checked-out branch, for the row's `on main` label.
    current: Option<String>,
    branches: Vec<BranchRow>,
    /// Remote-tracking refs without a local twin (the listing hides the
    /// mirrors): never the checkout, never disabled — reviewing one is
    /// always meaningful.
    remote_branches: Vec<BranchRow>,
    /// The open pull requests of the GitHub origin, newest first —
    /// empty until the fetch lands.
    pull_requests: Vec<PrRow>,
    /// Whether the GitHub integration applies — the Pull Requests tab
    /// stands or falls with it. It stands up at once (the fetch that
    /// would say otherwise may still be in flight) and falls on the
    /// answer that says no GitHub origin, no stored sign-in.
    pr_applicable: bool,
    /// The tab the bar shows selected — it rides the screen's entity,
    /// so returning to the project lands where the reviewer left off.
    active: ProjectTab,
    /// The query the search still holds: a row update re-filters with it,
    /// so the picker shows what the reviewer asked to see across every
    /// refresh — and every source's rows are filtered as they stand, so
    /// the query follows the reviewer across tabs.
    query: String,
    /// Indices into each source's rows surviving the current query.
    filtered_local: Vec<usize>,
    filtered_remote: Vec<usize>,
    filtered_prs: Vec<usize>,
    /// The keyboard selection.
    selection: Option<PickerSelection>,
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

/// The indices of the branch-ish rows the lowercased query keeps —
/// every row when there is no query, the name's matches otherwise.
fn filter_branch_rows(rows: &[BranchRow], query: &str) -> Vec<usize> {
    rows.iter()
        .enumerate()
        .filter(|(_, row)| query.is_empty() || row.name.to_lowercase().contains(query))
        .map(|(ix, _)| ix)
        .collect()
}

/// What a picker row shows of a pull request: the number and title in
/// the label, the author, the fork flag and the repository or branch
/// the head rides in, the base, and the verdict's badge. The head SHA
/// and the activity stamp are the watcher's business, not the row's —
/// a list differing only in them shows the same rows; a moved verdict
/// is the row's own news — the badge stands or falls with it.
#[derive(PartialEq, Eq)]
struct RowIdentity {
    number: u64,
    title: String,
    author: String,
    head_repo: Option<String>,
    head_ref: String,
    base_ref: String,
    fork: bool,
    review_decision: Option<ReviewDecision>,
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
        review_decision: pr.review_decision,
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
            // The tab stands up at once: the fetch that would take it
            // down may still be in flight.
            pr_applicable: true,
            active: ProjectTab::default(),
            query: String::new(),
            filtered_local: Vec::new(),
            filtered_remote: Vec::new(),
            filtered_prs: Vec::new(),
            selection: None,
        };
        // The initial filter: nothing queried, every source whole.
        delegate.apply_query("");
        delegate
    }

    /// The filtered rows of a source, as the list shows them.
    fn filtered(&self, tab: ProjectTab) -> &[usize] {
        match tab {
            ProjectTab::Local => &self.filtered_local,
            ProjectTab::Remote => &self.filtered_remote,
            ProjectTab::PullRequests => &self.filtered_prs,
        }
    }

    /// Whether a tab's source stands right now: the Pull Requests tab
    /// falls with the GitHub integration, the Remote tab without remote
    /// refs, the Local tab always.
    const fn tab_visible(&self, tab: ProjectTab) -> bool {
        match tab {
            ProjectTab::PullRequests => self.pr_applicable,
            ProjectTab::Local => true,
            ProjectTab::Remote => !self.remote_branches.is_empty(),
        }
    }

    /// The tabs that stand, in bar order.
    fn visible_tabs(&self) -> Vec<ProjectTab> {
        ProjectTab::ALL
            .iter()
            .copied()
            .filter(|&tab| self.tab_visible(tab))
            .collect()
    }

    /// The active tab falls back to the first standing one when its
    /// source empties or falls away under it — the Local tab always
    /// stands, so the fallback always lands.
    fn ensure_active_visible(&mut self) {
        if !self.tab_visible(self.active) {
            self.active = ProjectTab::ALL
                .iter()
                .copied()
                .find(|&tab| self.tab_visible(tab))
                .unwrap_or(ProjectTab::Local);
        }
    }

    /// Whether the pinned staged row stands: the tree carries
    /// uncommitted changes, and the query (when there is one) matches
    /// the row's label.
    fn staged_visible(&self) -> bool {
        self.working_tree.is_some() && (self.query.is_empty() || STAGED_LABEL.contains(&self.query))
    }

    /// Swap the rows under a standing list: the branches, remote refs,
    /// markers and stats a fresh worker answer carries, then a re-filter
    /// with the query the search still holds. The active tab falls back
    /// when its source empties, and the selection goes with the rows —
    /// the row it pointed at may be gone or moved.
    fn update_info(&mut self, info: &ProjectInfo) {
        self.branches = branch_rows(info);
        self.remote_branches = remote_rows(info);
        self.current.clone_from(&info.current);
        self.working_tree.clone_from(&info.working_tree);
        self.ensure_active_visible();
        let query = self.query.clone();
        self.apply_query(&query);
    }

    /// Swap the pull-request rows under a standing list and stand the
    /// Pull Requests tab's visibility on `applicable`: a fresh worker
    /// answer's requests, then a re-filter with the query the search
    /// still holds — the git rows stand as they were. The selection goes
    /// with the rows: the row it pointed at may be gone or moved.
    fn update_pull_requests(&mut self, pulls: &[PullRequest], applicable: bool) {
        self.pull_requests = pr_rows(pulls);
        self.pr_applicable = applicable;
        self.ensure_active_visible();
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

    /// Refilter every source against the lowercased query — the search's
    /// whole job. Every tab's rows are filtered as they stand, so the
    /// query follows the reviewer across tabs. The selection resets: the
    /// old row may be gone.
    fn apply_query(&mut self, query: &str) {
        // The standing query: a row update re-filters with it.
        query.clone_into(&mut self.query);
        self.filtered_local = filter_branch_rows(&self.branches, query);
        self.filtered_remote = filter_branch_rows(&self.remote_branches, query);
        // The pull-request rows match their label, author, and head
        // branch — the search text `pr_rows` builds.
        self.filtered_prs = self
            .pull_requests
            .iter()
            .enumerate()
            .filter(|(_, row)| query.is_empty() || row.search.contains(query))
            .map(|(ix, _)| ix)
            .collect();
        self.selection = None;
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

    /// The review target at filtered row `row` of the active tab, if
    /// any — the disabled default-branch row has none. Remote refs are
    /// always reviewable; so are pull requests.
    fn target_at(&self, row: usize) -> Option<ReviewTarget> {
        match self.active {
            ProjectTab::Local => self.filtered_local.get(row).and_then(|&ix| {
                let branch = &self.branches[ix];
                (!branch.disabled).then(|| ReviewTarget::Branch {
                    branch: branch.name.clone(),
                })
            }),
            ProjectTab::Remote => self
                .filtered_remote
                .get(row)
                .map(|&ix| ReviewTarget::Branch {
                    branch: self.remote_branches[ix].name.clone(),
                }),
            ProjectTab::PullRequests => self.filtered_prs.get(row).map(|&ix| {
                let pr = &self.pull_requests[ix].pr;
                ReviewTarget::PullRequest {
                    number: pr.number,
                    title: pr.title.clone(),
                    base: pr.base_ref.clone(),
                }
            }),
        }
    }

    /// The screen's handle, set by the screen right after construction —
    /// the list entity exists before the screen entity does.
    fn set_weak(&mut self, weak: WeakEntity<ProjectScreen>) {
        self.weak = Some(weak);
    }

    /// One arrow-key step over the standing selection: the pinned staged
    /// row first (when it stands), then the active tab's filtered rows —
    /// `down` moves one stop down, `up` one stop up, clamped at both
    /// ends. The walk stays inside the tab; an empty walk has no
    /// selection, and a selectionless walk lands on the first stop.
    /// Disabled rows count: the default branch is a stop like any
    /// other — confirming it simply opens nothing.
    fn stepped_selection(
        &self,
        current: Option<PickerSelection>,
        down: bool,
    ) -> Option<PickerSelection> {
        let mut stops: Vec<PickerSelection> = Vec::new();
        if self.staged_visible() {
            stops.push(PickerSelection::Staged);
        }
        stops.extend((0..self.filtered(self.active).len()).map(PickerSelection::Row));
        if stops.is_empty() {
            return None;
        }
        let Some(current) = current else {
            return Some(stops[0]);
        };
        let Some(pos) = stops.iter().position(|&stop| stop == current) else {
            return Some(stops[0]);
        };
        let pos = if down {
            (pos + 1).min(stops.len() - 1)
        } else {
            pos.saturating_sub(1)
        };
        Some(stops[pos])
    }

    /// A branch-ish row: the name, the green `current` tag when checked
    /// out, and the base it compares against. A disabled row carries no
    /// click — the component renders it muted and suppresses the click;
    /// there is nothing to review.
    fn render_ref_row(
        &self,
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
            .selected(self.selection == Some(PickerSelection::Row(display_row)))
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
                        this.child(
                            Tag::color(ColorName::Green)
                                .outline()
                                .small()
                                .child("current"),
                        )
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
            .selected(self.selection == Some(PickerSelection::Row(display_row)))
            .accessibility_label(label.clone())
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .overflow_hidden()
                    .child(div().text_ellipsis().child(label))
                    // The verdict's badge right after the label: the
                    // answer the request carries is what the row is
                    // read for — approved, or changes requested. A
                    // request carrying no verdict stands no badge.
                    // The tag rides the app's one verdict shape — the
                    // list and the review page reading alike.
                    .when_some(pr.review_decision, |this, decision| {
                        this.child(
                            div()
                                .debug_selector(|| "pr-row-verdict".to_owned())
                                .flex_none()
                                .child(ui::tag::review_decision_tag(decision)),
                        )
                    })
                    .when(pr.fork, |this| {
                        this.child(
                            Tag::color(ColorName::Purple)
                                .outline()
                                .small()
                                .child("fork"),
                        )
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
    /// and branch names — every source's rows, so the query stands
    /// across tabs.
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
        // One section: the tabs stand above the list, the active tab's
        // rows are its single section.
        1
    }

    fn items_count(&self, section: usize, _cx: &gpui_kit::App) -> usize {
        if section == 0 {
            self.filtered(self.active).len()
        } else {
            0
        }
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<ListItem> {
        if ix.section != 0 {
            return None;
        }
        let muted = cx.theme().muted_foreground;
        match self.active {
            ProjectTab::Local => {
                let &row_ix = self.filtered_local.get(ix.row)?;
                Some(self.render_ref_row("branch", ix.row, &self.branches[row_ix], muted))
            }
            ProjectTab::Remote => {
                let &row_ix = self.filtered_remote.get(ix.row)?;
                Some(self.render_ref_row("remote", ix.row, &self.remote_branches[row_ix], muted))
            }
            ProjectTab::PullRequests => {
                let &row_ix = self.filtered_prs.get(ix.row)?;
                Some(self.render_pr_row(ix.row, &self.pull_requests[row_ix], muted))
            }
        }
    }

    /// The active tab's empty state: what stands in place of the rows —
    /// the query's miss when there is one, the source's own emptiness
    /// otherwise.
    fn render_empty(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let message = match (self.active, self.query.is_empty()) {
            (ProjectTab::PullRequests, true) => "No open pull requests",
            (ProjectTab::PullRequests, false) => "No pull requests match the search",
            (ProjectTab::Local, true) => "No branches in this repository",
            (ProjectTab::Local, false) => "No branches match the search",
            (ProjectTab::Remote, true) => "No remote branches",
            (ProjectTab::Remote, false) => "No remote branches match the search",
        };
        v_flex()
            .debug_selector(|| "picker-empty".to_owned())
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .text_color(muted.opacity(0.6))
            .child(Icon::new(IconName::Inbox).size_12())
            .child(div().text_sm().child(message))
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) {
        self.selection = ix.map(|ix| PickerSelection::Row(ix.row));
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
    fn the_staged_row_hides_with_a_clean_tree() {
        let clean = delegate(&["main"], Some("main"), Some("main"), None, &[]);
        assert!(!clean.staged_visible());

        let mut dirty = delegate(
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
        assert!(dirty.staged_visible());

        // The query matches the row's label — a miss hides it.
        dirty.apply_query("stag");
        assert!(dirty.staged_visible());
        dirty.apply_query("zzz");
        assert!(!dirty.staged_visible());
    }

    #[test]
    fn the_tabs_follow_their_sources() {
        // Every source stands: all three tabs, in bar order.
        let mut full = delegate(
            &["main"],
            Some("main"),
            Some("main"),
            None,
            &["origin/hotfix"],
        );
        full.update_pull_requests(&[pr(1, "Open")], true);
        assert_eq!(
            full.visible_tabs(),
            vec![
                ProjectTab::PullRequests,
                ProjectTab::Local,
                ProjectTab::Remote
            ]
        );

        // No remote refs: the Remote tab falls.
        let no_remotes = delegate(&["main"], Some("main"), Some("main"), None, &[]);
        assert_eq!(
            no_remotes.visible_tabs(),
            vec![ProjectTab::PullRequests, ProjectTab::Local]
        );

        // The integration falls away: the Pull Requests tab falls with
        // it — and the active tab falls back to the first standing one.
        full.update_pull_requests(&[], false);
        assert_eq!(
            full.visible_tabs(),
            vec![ProjectTab::Local, ProjectTab::Remote]
        );
        assert_eq!(full.active, ProjectTab::Local);
    }

    #[test]
    fn the_default_branch_row_is_disabled_and_targetless() {
        let mut picker = delegate(&["feature", "main"], Some("main"), Some("main"), None, &[]);
        picker.active = ProjectTab::Local;
        // Rows keep the worker's order: `feature` first, `main` second.
        assert_eq!(
            picker.target_at(0),
            Some(ReviewTarget::Branch {
                branch: "feature".to_owned()
            })
        );
        assert_eq!(picker.target_at(1), None, "the base row has no target");

        // Without a resolved base nothing is disabled.
        let mut baseless = delegate(&["feature", "main"], Some("main"), None, None, &[]);
        baseless.active = ProjectTab::Local;
        assert!(baseless.target_at(1).is_some());
    }

    #[test]
    fn the_remote_tab_reviews_like_any_branch() {
        // The listing already hides refs with a local twin; what
        // reaches the picker reviews like any branch — no tag, never
        // disabled.
        let mut picker = delegate(
            &["main", "feature"],
            Some("main"),
            Some("main"),
            None,
            &["origin/hotfix", "origin/experimental"],
        );
        picker.active = ProjectTab::Remote;
        // The worker's order stands: rows render as given.
        assert_eq!(picker.filtered(ProjectTab::Remote), vec![0, 1]);
        assert_eq!(
            picker.target_at(0),
            Some(ReviewTarget::Branch {
                branch: "origin/hotfix".to_owned()
            })
        );
        assert_eq!(
            picker.target_at(1),
            Some(ReviewTarget::Branch {
                branch: "origin/experimental".to_owned()
            })
        );
    }

    #[test]
    fn the_query_filters_the_active_tab_and_follows_across_tabs() {
        let mut picker = delegate(
            &["feature", "fix/parser"],
            Some("feature"),
            Some("main"),
            Some(WorkingTreeStats {
                files: 1,
                added: 0,
                deleted: 0,
            }),
            &["origin/fix"],
        );
        picker.active = ProjectTab::Local;
        // The default view shows the tab whole.
        assert_eq!(picker.filtered(ProjectTab::Local), vec![0, 1]);

        // A branch query drops the other branch…
        picker.apply_query("fix");
        assert_eq!(picker.filtered(ProjectTab::Local), vec![1]);
        // …and hides the pinned row, whose label does not match.
        assert!(!picker.staged_visible());

        // The staged row matches its own label.
        picker.apply_query("staged");
        assert!(picker.staged_visible());
        assert_eq!(picker.filtered(ProjectTab::Local), Vec::<usize>::new());

        // The query follows the reviewer across tabs: every source's
        // rows stand filtered, so the tab picked up re-filters with the
        // same query.
        picker.apply_query("fix");
        picker.active = ProjectTab::Remote;
        assert_eq!(picker.filtered(ProjectTab::Remote), vec![0]);
    }

    #[test]
    fn update_info_swaps_the_rows_and_keeps_the_query() {
        let mut picker = delegate(&["feature", "main"], Some("main"), Some("main"), None, &[]);
        picker.active = ProjectTab::Local;
        picker.apply_query("feat");
        picker.selection = Some(PickerSelection::Row(0));
        assert_eq!(picker.filtered(ProjectTab::Local), vec![0]);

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
        assert_eq!(picker.filtered(ProjectTab::Local), vec![0]);
        // The markers and stats came with the answer.
        assert_eq!(picker.working_tree_detail(), "on main · 1 file · +2 −0");
        // The selection went with the rows.
        assert_eq!(picker.selection, None);

        // An unchanged answer leaves the picker exactly as it was.
        let before = (picker.filtered_local.clone(), picker.branches.len());
        picker.update_info(&info);
        assert_eq!(
            (picker.filtered_local.clone(), picker.branches.len()),
            before
        );
    }

    #[test]
    fn the_active_tab_falls_back_when_its_source_goes() {
        let mut picker = delegate(
            &["main"],
            Some("main"),
            Some("main"),
            None,
            &["origin/hotfix"],
        );
        // The Pull Requests tab stands up at once and is the active
        // one…
        assert_eq!(picker.active, ProjectTab::PullRequests);
        // …the integration falls away: the tab falls with it, and the
        // walk lands on the first standing one.
        picker.update_pull_requests(&[], false);
        assert!(!picker.tab_visible(ProjectTab::PullRequests));
        assert_eq!(picker.active, ProjectTab::Local);

        // The Remote tab stands only while remote refs do: an answer
        // without them takes it down — and the active tab with it. The
        // fallback lands on the first standing one: the Pull Requests
        // tab stands until a fetch says otherwise.
        let mut remote_picker = delegate(
            &["main"],
            Some("main"),
            Some("main"),
            None,
            &["origin/hotfix"],
        );
        remote_picker.active = ProjectTab::Remote;
        let info = info(&["main"], Some("main"), Some("main"), None, &[]);
        remote_picker.update_info(&info);
        assert_eq!(
            remote_picker.visible_tabs(),
            vec![ProjectTab::PullRequests, ProjectTab::Local]
        );
        assert_eq!(remote_picker.active, ProjectTab::PullRequests);
    }

    #[test]
    fn arrow_keys_step_over_the_pinned_row_and_the_active_tab() {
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
        picker.active = ProjectTab::Local;
        // The pinned staged row first, then both branches — the walk
        // stays inside the tab: the remote ref is no stop.
        let staged = PickerSelection::Staged;
        let feature = PickerSelection::Row(0);
        let main = PickerSelection::Row(1);
        assert_eq!(picker.stepped_selection(None, true), Some(staged));
        assert_eq!(picker.stepped_selection(Some(staged), true), Some(feature));
        assert_eq!(picker.stepped_selection(Some(feature), true), Some(main));
        // The last stop clamps; Up walks the same path back.
        assert_eq!(picker.stepped_selection(Some(main), true), Some(main));
        assert_eq!(picker.stepped_selection(Some(main), false), Some(feature));
        assert_eq!(picker.stepped_selection(Some(staged), false), Some(staged));

        // A query that keeps one row leaves the tab clamped…
        picker.apply_query("main");
        assert_eq!(
            picker.stepped_selection(Some(PickerSelection::Row(0)), true),
            Some(PickerSelection::Row(0))
        );
        // …and a walk with no stops at all has no selection.
        picker.apply_query("zzz");
        assert_eq!(
            picker.stepped_selection(Some(PickerSelection::Row(0)), true),
            None
        );
    }

    #[test]
    fn the_walk_starts_on_the_first_row_with_a_clean_tree() {
        let mut picker = PickerDelegate::new(
            None,
            &info(&["feature", "main"], Some("main"), Some("main"), None, &[]),
        );
        picker.update_pull_requests(&[pr(12, "Add a thing")], true);
        // The clean tree hides the pinned row: the active tab's rows
        // are the first stops.
        picker.active = ProjectTab::Local;
        assert!(!picker.staged_visible());
        let feature = PickerSelection::Row(0);
        let main = PickerSelection::Row(1);
        assert_eq!(picker.stepped_selection(None, true), Some(feature));
        assert_eq!(picker.stepped_selection(Some(feature), true), Some(main));
        assert_eq!(picker.stepped_selection(Some(main), true), Some(main));
        assert_eq!(picker.stepped_selection(Some(main), false), Some(feature));

        // The walk follows the active tab: on the Pull Requests tab
        // the request is the only stop.
        picker.active = ProjectTab::PullRequests;
        let pull = PickerSelection::Row(0);
        assert_eq!(picker.stepped_selection(None, true), Some(pull));
        assert_eq!(picker.stepped_selection(Some(pull), true), Some(pull));
        assert_eq!(picker.stepped_selection(Some(pull), false), Some(pull));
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
            review_decision: None,
        }
    }

    /// A picker with the pull-request rows swapped in.
    fn delegate_with_prs(pulls: &[PullRequest]) -> PickerDelegate {
        let mut picker = delegate(&["main"], Some("main"), Some("main"), None, &[]);
        picker.update_pull_requests(pulls, true);
        picker
    }

    #[test]
    fn the_pull_request_rows_review_like_any_branch() {
        let mut picker = delegate_with_prs(&[pr(12, "Add a thing"), pr(7, "Fix")]);
        picker.active = ProjectTab::PullRequests;
        // The worker's order stands: rows render as given.
        assert_eq!(picker.filtered(ProjectTab::PullRequests), vec![0, 1]);
        assert_eq!(
            picker.target_at(0),
            Some(ReviewTarget::PullRequest {
                number: 12,
                title: "Add a thing".to_owned(),
                base: "main".to_owned(),
            })
        );
        assert_eq!(
            picker.target_at(1),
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
        assert_eq!(picker.filtered(ProjectTab::PullRequests), vec![0]);
        picker.apply_query("parser");
        assert_eq!(picker.filtered(ProjectTab::PullRequests), vec![1]);
        // …as does the author.
        picker.apply_query("contributor");
        assert_eq!(picker.filtered(ProjectTab::PullRequests), vec![0, 1]);
        // A miss leaves the tab empty — every source's rows stand
        // filtered, so the query misses them all.
        picker.apply_query("zzz");
        assert_eq!(
            picker.filtered(ProjectTab::PullRequests),
            Vec::<usize>::new()
        );
        assert_eq!(picker.filtered(ProjectTab::Local), Vec::<usize>::new());
    }

    #[test]
    fn update_pull_requests_swaps_the_rows_and_keeps_the_query() {
        let mut picker = delegate_with_prs(&[pr(12, "Add a thing")]);
        picker.apply_query("thing");
        assert_eq!(picker.filtered(ProjectTab::PullRequests), vec![0]);
        picker.selection = Some(PickerSelection::Row(0));

        // A fresh answer: #12 is retitled, #7 joins.
        picker.update_pull_requests(&[pr(12, "Add a different thing"), pr(7, "Fix")], true);
        // The standing query still holds: it picks the retitled row out.
        assert_eq!(picker.filtered(ProjectTab::PullRequests), vec![0]);
        // The selection went with the rows.
        assert_eq!(picker.selection, None);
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

    /// A moved verdict is the row's own news: the badge stands or
    /// falls with it, so a list differing in nothing but the verdict
    /// swaps the rows — while the same verdict standing, or no verdict
    /// on either side, leaves them undisturbed.
    #[test]
    fn a_moved_verdict_swaps_the_rows() {
        let standing = pr(12, "Add a thing");
        let picker = delegate_with_prs(std::slice::from_ref(&standing));
        // The approval arriving: the badge stands — a different row.
        let mut approved = standing.clone();
        approved.review_decision = Some(ReviewDecision::Approved);
        assert!(
            picker.pull_requests_differ(std::slice::from_ref(&approved)),
            "the approval arriving swaps the rows"
        );
        // The same verdict standing: no difference.
        let picker = delegate_with_prs(std::slice::from_ref(&approved));
        assert!(!picker.pull_requests_differ(std::slice::from_ref(&approved)));
        // The verdict moving to a request for changes: a different
        // row — the badge's own news.
        let mut changes = approved;
        changes.review_decision = Some(ReviewDecision::ChangesRequested);
        assert!(picker.pull_requests_differ(std::slice::from_ref(&changes)));
        // The verdict falling away: the badge falls — a different row.
        assert!(
            picker.pull_requests_differ(std::slice::from_ref(&standing)),
            "the verdict falling away swaps the rows"
        );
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
                    None,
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

    /// The tab bar stands over the picker, and picking a tab stands it
    /// up: the delegate follows, and picking the standing tab again is
    /// a no-op.
    #[gpui_kit::test]
    fn the_tab_click_swaps_the_picked_tab_up(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let repo = crate::testutil::repo_with_branches();
        let stack = cx.new(|_| NavStackState::new());
        let worker = worker::spawn();
        let info = ProjectInfo {
            remote_branches: vec!["origin/hotfix".to_owned()],
            ..info(&["feature", "main"], Some("main"), Some("main"), None, &[])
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
                None,
                window,
                cx,
            )
        });
        settle(cx);
        assert!(
            cx.debug_bounds("project-tabs").is_some(),
            "the tab bar renders over the picker"
        );

        // The picked tab stands up…
        let active = cx.update(|window, cx| {
            screen.update(cx, |screen, cx| {
                screen.set_active_tab(ProjectTab::Remote, window, cx);
                screen.list.read(cx).delegate().active
            })
        });
        assert_eq!(active, ProjectTab::Remote);
        // …and picking the standing tab again changes nothing.
        let active = cx.update(|window, cx| {
            screen.update(cx, |screen, cx| {
                screen.set_active_tab(ProjectTab::Remote, window, cx);
                screen.list.read(cx).delegate().active
            })
        });
        assert_eq!(active, ProjectTab::Remote);
    }

    /// The verdict's badge stands on the pull-request row: the approval
    /// or the request for changes the row carries — GitHub's own
    /// decision, the list's answer to "was it approved?" — and a row
    /// carrying no verdict stands no badge.
    #[gpui_kit::test]
    fn the_pr_row_carries_its_verdict_badge(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let repo = crate::testutil::repo_with_branches();
        let stack = cx.new(|_| NavStackState::new());
        let worker = worker::spawn();
        let info = info(&["feature", "main"], Some("main"), Some("main"), None, &[]);
        let repo_path = repo.path().to_path_buf();
        let (screen, cx) = cx.add_window_view(move |window, cx| {
            ProjectScreen::new(
                None,
                stack.clone(),
                repo_path.clone(),
                &info,
                window.window_handle(),
                worker.clone(),
                None,
                window,
                cx,
            )
        });
        // The rows stand: #12 approved, #7 carrying no verdict — the
        // Pull Requests tab picked over them.
        let mut approved = pr(12, "Add a thing");
        approved.review_decision = Some(ReviewDecision::Approved);
        let requests = {
            let mut changes = pr(7, "Fix");
            changes.review_decision = Some(ReviewDecision::ChangesRequested);
            changes
        };
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| {
                screen.apply_pulled_requests(&[approved, requests], cx);
                screen.set_active_tab(ProjectTab::PullRequests, window, cx);
            });
        });
        settle(cx);
        // The badge stands on the rows…
        assert!(
            cx.debug_bounds("pr-row-verdict").is_some(),
            "the verdict's badge stands on the row"
        );
        // …and a list carrying no verdict stands none: #12 and #7
        // both without their decisions.
        let bare = [pr(12, "Add a thing"), pr(7, "Fix")];
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| {
                screen.apply_pulled_requests(&bare, cx);
                screen.set_active_tab(ProjectTab::PullRequests, window, cx);
            });
        });
        settle(cx);
        assert!(
            cx.debug_bounds("pr-row-verdict").is_none(),
            "a row carrying no verdict stands no badge"
        );
    }

    /// The pinned staged row stands while the tree carries uncommitted
    /// changes, and falls with them — the same discipline the stage-all
    /// strip keeps.
    #[gpui_kit::test]
    fn the_staged_strip_stands_only_with_uncommitted_changes(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let repo = crate::testutil::repo_with_branches();
        let stack = cx.new(|_| NavStackState::new());
        let worker = worker::spawn();
        let info = ProjectInfo {
            working_tree: Some(WorkingTreeStats {
                files: 1,
                added: 0,
                deleted: 0,
            }),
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
                None,
                window,
                cx,
            )
        });
        settle(cx);
        assert!(
            cx.debug_bounds("staged-strip").is_some(),
            "the strip stands while the tree is dirty"
        );
        // The strip stands above the tab bar: the pinned row sits
        // between the header and the tabs, not among the list's rows.
        let strip = cx.debug_bounds("staged-strip").expect("the strip draws");
        let tabs = cx.debug_bounds("project-tabs").expect("the tab bar draws");
        assert!(
            strip.bottom() <= tabs.top(),
            "the strip stands above the tab bar: {strip:?} vs {tabs:?}"
        );

        // A clean tree takes the strip down.
        screen.update(cx, |screen, cx| {
            screen.list.update(cx, |list, cx| {
                list.delegate_mut().working_tree = None;
                cx.notify();
            });
        });
        settle(cx);
        assert!(
            cx.debug_bounds("staged-strip").is_none(),
            "a clean tree hides the strip"
        );
    }

    /// An empty tab says so in place of the rows: the source's own
    /// emptiness, named.
    #[gpui_kit::test]
    fn the_empty_tab_says_so(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let repo = crate::testutil::repo_with_branches();
        let stack = cx.new(|_| NavStackState::new());
        let worker = worker::spawn();
        // No branches, no remote refs, no pull requests: every source
        // stands empty — the active tab's emptiness shows in place of
        // the rows.
        let info = info(&[], None, None, None, &[]);
        let repo_path = repo.path().to_path_buf();
        let (_screen, cx) = cx.add_window_view(move |window, cx| {
            ProjectScreen::new(
                None,
                stack.clone(),
                repo_path.clone(),
                &info,
                window.window_handle(),
                worker.clone(),
                None,
                window,
                cx,
            )
        });
        settle(cx);
        assert!(
            cx.debug_bounds("picker-empty").is_some(),
            "the empty tab says so in place of the rows"
        );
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
                None,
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

    /// Stage-all rides the status bar: the click stands the bar's entry
    /// and the screen's stage flag up together — a second click stands
    /// down with the button, queueing no duplicate job whose superseded
    /// reply would surface as a spurious complaint — and the answer's
    /// landing carries both down.
    #[gpui_kit::test]
    fn the_stage_all_rides_the_status_bar(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let repo = crate::testutil::repo_with_branches();
        // A component-rooted window over the root — the same wrapper
        // `gpui_kit::open_window` installs: the draws below need its
        // window state, and the toast rides its render.
        let app_slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = app_slot.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| RediffApp::new(None, window, cx));
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let app = app_slot.borrow().clone().expect("the root view");

        let stack = cx.update(|_window, cx| cx.new(|_| NavStackState::new()));
        let worker = worker::spawn();
        let info = ProjectInfo {
            repo_root: repo.path().to_path_buf(),
            unstaged: Some(1),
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
                    None,
                    window,
                    cx,
                )
            })
        });
        // The worker is a real thread: parking stands allowed for the
        // wakes its replies trigger.
        cx.cx.dispatcher.allow_parking();

        // The click: the flag and the bar's entry stand together.
        cx.update(|_window, cx| {
            project.update(cx, ProjectScreen::stage_all);
        });
        let staging = cx.update(|_window, cx| project.read(cx).staging);
        let busy = cx.update(|_window, cx| app.read(cx).busy.clone());
        assert!(staging, "the screen's stage flag stands");
        assert!(
            busy.iter()
                .any(|entry| entry.activity == Activity::StageAll),
            "the bar's entry stands with it: {busy:?}"
        );

        // The second click stands down with the button — the flag
        // stands unmoved, no duplicate job queued.
        cx.update(|_window, cx| {
            project.update(cx, ProjectScreen::stage_all);
        });
        let staging = cx.update(|_window, cx| project.read(cx).staging);
        assert!(
            staging,
            "the guarded second click leaves the stage standing"
        );

        // The landing carries both down. Each turn parks and draws —
        // the draws give the worker's real git process its wall-clock
        // time to run, the same mix the root's bar tests ride.
        let mut staging = true;
        for _ in 0..200 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
            staging = cx.update(|_window, cx| project.read(cx).staging);
            if !staging {
                break;
            }
        }
        assert!(!staging, "the stage's landing carries the flag down");
        let busy = cx.update(|_window, cx| app.read(cx).busy.clone());
        assert!(
            !busy
                .iter()
                .any(|entry| entry.activity == Activity::StageAll),
            "the landing carries the bar's entry down: {busy:?}"
        );
    }
}
