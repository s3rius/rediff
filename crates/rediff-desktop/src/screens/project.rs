//! The Project screen's entity (§6.3): the opened folder, its branch list
//! and search input, the refresh flow after a checkout, and starting a
//! review — a row click or Enter pushes the review page over this one.

use std::path::PathBuf;

use gpui_kit::{
    Focusable as _,
    AnyWindowHandle, AppContext as _, Context, Entity, Subscription, WeakEntity, Window,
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
    views::project_view::BranchListDelegate,
    worker::{self, Outcome, WorkerHandle},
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
    pub(crate) search: Entity<InputState>,
    pub(crate) list: Entity<ListState<BranchListDelegate>>,
    /// Kept alive for the screen's lifetime — dropping a subscription
    /// detaches the event wiring. Replaced wholesale on every refresh.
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
        repo_root: PathBuf,
        branches: &[String],
        current: Option<&str>,
        window_handle: AnyWindowHandle,
        worker: WorkerHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // The delegate's handle to the screen is attached by `set_weak_self`
        // right after construction — the list exists before the screen.
        let delegate = BranchListDelegate::new(None, branches, current);
        // The search input and the list need the window at hand — the same
        // construction `apply_info` repeats after a refresh.
        let search = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_placeholder("Search branches…", window, cx);
            input
        });
        let list = cx.new(|cx| ListState::new(delegate, window, cx));
        let subs = Self::wire(cx, &search, &list);
        Self {
            weak,
            weak_self: None,
            stack,
            folder,
            repo_root,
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
        self.list.update(cx, |list, _| list.delegate_mut().set_weak(weak));
    }

    /// A branch row was clicked (or Enter pressed): push a fresh review
    /// page over the branch list and start the session (§5.2, §5.4). The
    /// page pops itself on its back button.
    pub fn open_review(&self, branch: &str, cx: &mut Context<Self>) {
        let stack = self.stack.clone();
        // One physical click reaches us twice (row on_click + the list's
        // Confirm); the second would stack a redundant page.
        let already = stack
            .read(cx)
            .current()
            .cloned()
            .and_then(|view| view.downcast::<ReviewScreen>().ok())
            .is_some_and(|review| review.update(cx, |r, _| r.loading && r.branch == branch));
        if already {
            return;
        }
        let Some((config, mode)) = entity::read_weak(self.weak.as_ref(), cx, |root| {
            (
                root.config.clone(),
                root.settings.read(cx).ui.diff_mode,
            )
        }) else {
            return;
        };
        let mode = match mode {
            DiffModePref::Unified => DiffMode::Unified,
            DiffModePref::Split => DiffMode::Split,
        };
        let review = cx.new(|cx| {
            ReviewScreen::new(
                self.weak.clone(),
                stack.clone(),
                self.window_handle,
                self.worker.clone(),
                branch.to_owned(),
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
    /// branch list instantly (§6.3); Enter confirms the selected branch —
    /// clicks are handled by the rows themselves.
    fn wire(
        cx: &mut Context<Self>,
        search: &Entity<InputState>,
        list: &Entity<ListState<BranchListDelegate>>,
    ) -> Vec<Subscription> {
        let search_sub = cx.subscribe(search, |screen, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                screen.on_search_changed(&input, cx);
            }
        });
        let list_sub = cx.subscribe(list, |screen, _list, ev: &ListEvent, cx| {
            if let ListEvent::Confirm(ix) = ev
                && let Some(branch) = screen.branch_at(ix.row, cx)
            {
                screen.open_review(&branch, cx);
            }
        });
        vec![search_sub, list_sub]
    }

    /// Re-read the branch list + current marker — after a checkout, or
    /// whenever the Project view is re-entered (§6.3).
    /// The `/` keybinding (§6.8): put the cursor in the branch search.
    pub fn focus_search(&mut self, cx: &mut Context<Self>) {
        let search = self.search.clone();
        let _ = self.window_handle.update(cx, |_view, window, cx| {
            search.read(cx).focus_handle(cx).focus(window, cx);
        });
    }

    pub fn refresh_branches(&mut self, cx: &mut Context<Self>) {
        let repo = self.repo_root.clone();
        self.generation += 1;
        let generation = self.generation;
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self
            .worker
            .send(worker::Job::RefreshBranches {
                repo,
                generation,
                reply: tx,
            })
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
                            crate::app::toast(screen.weak.as_ref(), err, cx);
                        }
                        _ => {}
                    }
                });
            }
        })
        .detach();
    }

    /// Rebuild the list around a fresh worker answer. The search input is
    /// rebuilt too — a refresh follows a checkout, and the query belonged
    /// to the pre-checkout list.
    fn apply_info(&mut self, info: &worker::ProjectInfo, cx: &mut Context<Self>) {
        let weak = self.weak_self.clone();
        let branches = info.branches.clone();
        let current = info.current.clone();
        let created = self.window_handle.update(cx, move |_view, window, cx| {
            let delegate = BranchListDelegate::new(weak, &branches, current.as_deref());
            let search = cx.new(|cx| {
                let mut input = InputState::new(window, cx);
                input.set_placeholder("Search branches…", window, cx);
                input
            });
            let list = cx.new(|cx| ListState::new(delegate, window, cx));
            (search, list)
        });
        let Ok((search, list)) = created else {
            crate::app::toast(self.weak.as_ref(), "the window closed underneath us", cx);
            return;
        };
        self.subs = Self::wire(cx, &search, &list);
        self.search = search;
        self.list = list;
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

    /// The branch name at filtered row `row`, if any.
    pub(crate) fn branch_at(&self, row: usize, cx: &gpui_kit::App) -> Option<String> {
        self.list.read(cx).delegate().branch_at(row)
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