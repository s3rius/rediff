//! The Project screen's entity (§6.3): the opened folder, its picker
//! list and search input, the refresh flow when the view is re-entered,
//! the repo watcher that keeps the list current while the view shows
//! (§ watcher), and starting a review — a row click or Enter pushes the
//! review page over this one.

use std::path::PathBuf;

use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, Focusable as _, Subscription, WeakEntity,
    Window,
    base::{NavMotion, NavStackState},
    component::{
        diff::DiffMode,
        input::{InputEvent, InputState},
        list::{ListEvent, ListState},
    },
};

use crate::{
    app::RediffApp,
    entity,
    screens::review::ReviewScreen,
    settings::DiffModePref,
    views::project_view::PickerDelegate,
    worker::{self, Outcome, ReviewTarget, WorkerHandle},
};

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
    pub(crate) folder: PathBuf,
    pub(crate) repo_root: PathBuf,
    /// The git state the picker list was last built from (§ watcher): a
    /// refresh that reads the same state changes nothing, one that reads
    /// a moved state updates the rows in place.
    info: worker::ProjectInfo,
    pub(crate) search: Entity<InputState>,
    pub(crate) list: Entity<ListState<PickerDelegate>>,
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
    /// Stamps every dispatched job; superseded results are ignored (§5.4).
    generation: u64,
}

impl ProjectScreen {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        weak: Option<WeakEntity<RediffApp>>,
        stack: Entity<NavStackState>,
        folder: PathBuf,
        info: &worker::ProjectInfo,
        window_handle: AnyWindowHandle,
        worker: WorkerHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // The delegate's handle to the screen is attached by `set_weak_self`
        // right after construction — the list exists before the screen.
        let delegate = PickerDelegate::new(None, info);
        // The search input and the list need the window at hand; they are
        // built once and never replaced — every refresh updates the
        // delegate's rows in place (§ watcher).
        let search = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_placeholder("Search…", window, cx);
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
    /// page over the picker and start the session (§5.2, §5.4). The page
    /// pops itself on its back button.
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
        let Some((config, mode)) = entity::read_weak(self.weak.as_ref(), cx, |root| {
            (root.config.clone(), root.settings.read(cx).ui.diff_mode)
        }) else {
            return;
        };
        let mode = match mode {
            DiffModePref::Unified => DiffMode::Unified,
            // Split stands as it is; Dynamic stands at split until the
            // first chunk's files resolve it (§6.6).
            DiffModePref::Split | DiffModePref::Dynamic => DiffMode::Split,
        };
        let review = cx.new(|cx| {
            ReviewScreen::new(
                self.weak.clone(),
                stack.clone(),
                self.window_handle,
                self.worker.clone(),
                target,
                mode,
                cx,
            )
        });
        let weak_self = review.downgrade();
        review.update(cx, |screen, _| screen.set_weak_self(weak_self));
        stack.update(cx, |stack, cx| {
            stack.push(review.clone(), NavMotion::Immediate, cx);
        });
        cx.notify();

        if !review.update(cx, |screen, cx| {
            screen.start(self.repo_root.clone(), config, cx)
        }) {
            // The worker is gone: take the page back off the stack.
            stack.update(cx, |stack, cx| {
                stack.pop(NavMotion::Immediate, cx);
            });
            crate::app::toast(
                self.weak.as_ref(),
                "the review worker is gone — restart the app",
                cx,
            );
        }
    }

    /// Search + list event wiring. Every search change re-filters the
    /// picker list instantly (§6.3); Enter confirms the selected row —
    /// clicks are handled by the rows themselves.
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

    /// The `/` keybinding (§6.8): put the cursor in the branch search.
    pub fn focus_search(&mut self, cx: &mut Context<Self>) {
        let search = self.search.clone();
        let _ = self.window_handle.update(cx, |_view, window, cx| {
            search.read(cx).focus_handle(cx).focus(window, cx);
        });
    }

    /// Re-read the branch list + current marker (§6.3): the tree may have
    /// moved outside the app while a review page covered this one, and
    /// the watcher asks for the same read every poll while the view
    /// shows. The answer lands in [`apply_info`](Self::apply_info),
    /// which changes the picker only when the state actually moved.
    pub fn refresh_branches(&mut self, cx: &mut Context<Self>) {
        let repo = self.repo_root.clone();
        self.generation += 1;
        let generation = self.generation;
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::RefreshBranches {
            repo,
            generation,
            reply: tx,
        }) {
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
                            crate::app::toast(screen.weak.as_ref(), err, cx);
                        }
                        _ => {}
                    }
                });
            }
        })
        .detach();
    }

    /// The repo watcher (§ watcher): while this page is the one on top of
    /// the stack, re-read the git state behind the branch list every
    /// [`REPO_WATCH_INTERVAL`](worker::REPO_WATCH_INTERVAL) and let
    /// `refresh_branches` apply whatever moved. The loop rides the screen
    /// entity: a superseded project drops with its watcher; a covered one
    /// wakes only to find itself not on top and sleeps again.
    fn spawn_repo_watch(cx: &Context<Self>) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            loop {
                cx.background_executor()
                    .timer(worker::REPO_WATCH_INTERVAL)
                    .await;
                let Some(screen) = this.upgrade() else {
                    return;
                };
                screen.update(cx, |screen, cx| {
                    if screen.is_current_page(cx) {
                        screen.refresh_branches(cx);
                    }
                });
            }
        })
        .detach();
    }

    /// Whether this screen is the page on top of the navigation stack:
    /// the watcher only re-reads git state for the page actually showing
    /// it (§ watcher) — a review page covering the picker, the settings
    /// page, any other: nothing to keep current.
    fn is_current_page(&self, cx: &Context<Self>) -> bool {
        self.stack
            .read(cx)
            .current()
            .is_some_and(|view| view.entity_id() == cx.entity_id())
    }

    /// Apply a fresh worker answer to the standing list (§ watcher). The
    /// state the picker was built from and the answer agree: nothing
    /// happens — rows, search query and selection stand as they were.
    /// They disagree: the delegate's rows swap in place and re-filter
    /// with the standing query. The search input and the list entity are
    /// never replaced — the wiring in `new` stays bound to them.
    fn apply_info(&mut self, info: &worker::ProjectInfo, cx: &mut Context<Self>) {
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
    /// any (§6.3).
    pub(crate) fn target_at(
        &self,
        section: usize,
        row: usize,
        cx: &gpui_kit::App,
    ) -> Option<ReviewTarget> {
        self.list.read(cx).delegate().target_at(section, row)
    }
}

impl gpui_kit::Render for ProjectScreen {
    fn render(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        crate::views::project_view::render(self)
    }
}
