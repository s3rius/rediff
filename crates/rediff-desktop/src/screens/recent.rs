//! The Recent screen's entity (§6.2): the recents store, the in-flight
//! open, and the whole open flow — job dispatch, generation guard,
//! outcome. A landed project is handed to the root, which builds the
//! Project screen around it.

use std::path::PathBuf;

use gpui_kit::{Context, WeakEntity};

use crate::{
    app::RediffApp,
    recent::RecentStore,
    worker::{self, Outcome, WorkerHandle},
};

pub struct RecentScreen {
    /// Set by the root right after construction (the root's own weak
    /// handle does not exist during `new`); the outcome handler and the
    /// failure toasts reach the root through it.
    weak: Option<WeakEntity<RediffApp>>,
    store: RecentStore,
    /// A project open is in flight: the root paints the loading state
    /// while this is set (§6.1).
    opening: Option<PathBuf>,
    worker: WorkerHandle,
    /// Stamps every dispatched job; superseded results are ignored (§5.4).
    generation: u64,
}

impl RecentScreen {
    pub fn new(worker: WorkerHandle) -> Self {
        Self {
            weak: None,
            store: RecentStore::load(),
            opening: None,
            worker,
            generation: 0,
        }
    }

    /// The root's handle, propagated when the root sets its own.
    pub fn set_weak(&mut self, weak: WeakEntity<RediffApp>) {
        self.weak = Some(weak);
    }

    /// The folder being opened, if any.
    pub const fn opening(&self) -> Option<&PathBuf> {
        self.opening.as_ref()
    }

    /// The visible recents, copied out so the rows borrow nothing.
    pub fn visible_entries(&mut self) -> Vec<PathBuf> {
        // `visible` drops vanished directories (and rewrites the file).
        self.store.visible().to_vec()
    }

    /// Kick the worker at `folder`: repo-root check, branch list, current
    /// marker (§5.3). On success the root builds the Project screen; on
    /// failure the app stays where it is and notifies (§6.2).
    pub fn dispatch_open_project(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.opening = Some(folder.clone());
        cx.notify();

        let (tx, rx) = futures::channel::oneshot::channel();
        if !self
            .worker
            .send(worker::Job::OpenProject {
                folder: folder.clone(),
                generation,
                reply: tx,
            })
        {
            self.opening = None;
            self.notify_root("the review worker is gone — restart the app", cx);
            return;
        }

        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    // A superseded job (or one whose reply was dropped):
                    // ignore it.
                    if generation != screen.generation {
                        return;
                    }
                    screen.opening = None;
                    match outcome {
                        Some(Outcome::Project(Ok(info))) => {
                            screen.store.open(folder.clone());
                            if let Some(root) =
                                screen.weak.as_ref().and_then(WeakEntity::upgrade)
                            {
                                root.update(cx, |app, cx| app.project_opened(folder, info, cx));
                            }
                        }
                        Some(Outcome::Project(Err(err))) => screen.notify_root(err, cx),
                        _ => screen.notify_root("the project open was lost — try again", cx),
                    }
                });
            }
        })
        .detach();
    }

    /// Toasts live in one place — the root's notification hub (§6.7).
    fn notify_root(&self, message: impl Into<String>, cx: &mut Context<Self>) {
        if let Some(root) = self.weak.as_ref().and_then(WeakEntity::upgrade) {
            let message = message.into();
            root.update(cx, |app, _cx| app.notify(message));
        }
    }
}