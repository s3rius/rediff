//! The Recent screen's entity (§6.2): the recents store and its rows. The
//! open flow itself lives on the root — opening a project replaces the
//! whole navigation stack, which is the root's to drive.

use std::path::{Path, PathBuf};

use gpui_kit::{Context, Render, WeakEntity, Window};

use crate::{app::RediffApp, recent::RecentStore};

pub struct RecentScreen {
    /// Set by the root right after construction; row clicks and the Open
    /// button reach the root's open flow through it.
    pub(crate) weak: Option<WeakEntity<RediffApp>>,
    /// The screen's own handle, set right after construction — the row's
    /// remove button reaches `forget` through it (§5.5).
    pub(crate) weak_self: Option<WeakEntity<Self>>,
    store: RecentStore,
}

impl RecentScreen {
    pub fn new() -> Self {
        Self {
            weak: None,
            weak_self: None,
            store: RecentStore::load(),
        }
    }

    /// The root's handle, propagated when the root sets its own.
    pub fn set_weak(&mut self, weak: WeakEntity<RediffApp>) {
        self.weak = Some(weak);
    }

    /// The screen's own handle, set right after construction.
    pub fn set_weak_self(&mut self, weak: WeakEntity<Self>) {
        self.weak_self = Some(weak);
    }

    /// Remember a freshly opened folder (§5.5).
    pub fn remember(&mut self, folder: PathBuf) {
        self.store.open(folder);
    }

    /// Remove a project from recents (§5.5): drop it from the store and
    /// persist, then re-render so the row disappears. Purely local — it
    /// never touches the open project or the navigation stack.
    pub fn forget(&mut self, path: &Path, cx: &mut Context<Self>) {
        self.store.remove(path);
        cx.notify();
    }

    /// The recents, most recent first. Pure read — the store drops
    /// vanished directories at load, never during a render.
    pub fn entries(&self) -> &[PathBuf] {
        self.store.entries()
    }
}

impl Render for RecentScreen {
    fn render(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        crate::views::recent_view::render(self, cx)
    }
}
