//! The Project screen's entity (§6.3): the opened folder, its branch list
//! and search input, and the refresh flow after a checkout. A row click or
//! Enter dispatches the review through the root — starting a review is a
//! cross-screen transition, so it belongs to the root, not here.

use std::path::PathBuf;

use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, Subscription, WeakEntity, Window,
    component::{
        input::{InputEvent, InputState},
        list::{ListEvent, ListState},
    },
};

use crate::{
    app::RediffApp,
    views::project_view::BranchListDelegate,
    worker::{self, Outcome, WorkerHandle},
};

pub struct ProjectScreen {
    /// Set at construction (by the time a project opens, the root's weak
    /// handle is long set): row clicks and Enter dispatch through it.
    weak: Option<WeakEntity<RediffApp>>,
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
        folder: PathBuf,
        repo_root: PathBuf,
        branches: &[String],
        current: Option<&str>,
        window_handle: AnyWindowHandle,
        worker: WorkerHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let delegate = BranchListDelegate::new(weak.clone(), branches, current);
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
                && let Some(root) = screen.weak.as_ref().and_then(WeakEntity::upgrade)
            {
                root.update(cx, |app, cx| app.review_branch(&branch, cx));
            }
        });
        vec![search_sub, list_sub]
    }

    /// Re-read the branch list + current marker — after a checkout, or
    /// whenever the Project view is re-entered (§6.3).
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
                        Some(Outcome::Project(Err(err))) => screen.notify_root(err, cx),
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
        let weak = self.weak.clone();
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
            self.notify_root("the window closed underneath us", cx);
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

    /// Toasts live in one place — the root's notification hub (§6.7).
    fn notify_root(&self, message: impl Into<String>, cx: &mut Context<Self>) {
        if let Some(root) = self.weak.as_ref().and_then(WeakEntity::upgrade) {
            let message = message.into();
            root.update(cx, |app, _cx| app.notify(message));
        }
    }
}