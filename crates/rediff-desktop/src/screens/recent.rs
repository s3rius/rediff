//! The Recent screen: recent project directories + an Open folder
//! button. The screen owns the recents store; the open flow itself lives
//! on the root — opening a project replaces the whole navigation stack,
//! which is the root's to drive. Stale entries are dropped silently at
//! load ([`RecentStore::load`]).
//!
//! The topbar renders this screen's search input: typing filters the
//! list by project name or path, instantly.

use std::path::{Path, PathBuf};

use gpui_kit::{
    Context, Focusable as _, FontWeight, IntoElement, Render, Subscription, WeakEntity, Window,
    component::{
        ActiveTheme as _, IconName, Sizable as _,
        button::{Button, ButtonVariants as _},
        empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle},
        h_flex,
        input::{InputEvent, InputState},
        v_flex,
    },
    div,
    prelude::*,
};

use crate::{app::RediffApp, entity, recent::RecentStore};

pub struct RecentScreen {
    /// Set by the root right after construction; row clicks and the Open
    /// button reach the root's open flow through it.
    weak: Option<WeakEntity<RediffApp>>,
    /// The screen's own handle, set right after construction — the row's
    /// remove button reaches `forget` through it.
    weak_self: Option<WeakEntity<Self>>,
    store: RecentStore,
    /// The topbar's search input, owned here so typing filters this
    /// screen's list. Read by the root during its render.
    pub(crate) search: gpui_kit::Entity<InputState>,
    /// The standing query, lowercased and trimmed — what `entries`
    /// filters by.
    query: String,
    /// Kept alive for the screen's lifetime — dropping a subscription
    /// detaches the event wiring.
    #[expect(dead_code)]
    search_sub: Subscription,
}

impl RecentScreen {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_placeholder("Search recent projects…", window, cx);
            input
        });
        let search_sub = cx.subscribe(&search, |screen, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                screen.on_search_changed(&input, cx);
            }
        });
        Self {
            weak: None,
            weak_self: None,
            store: RecentStore::load(),
            search,
            query: String::new(),
            search_sub,
        }
    }

    /// The `/` keybinding: put the cursor in the topbar search. Takes
    /// the window the action listener already holds — going through
    /// `window_handle.update` instead would re-enter `update_window`
    /// while key dispatch already holds it, and fail with "window not
    /// found". (`&mut Window` is required by `FocusHandle::focus` —
    /// clippy's needless-pass-by-ref-mut false-positives through the
    /// temporary chain.)
    #[allow(clippy::needless_pass_by_ref_mut)]
    pub fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.read(cx).focus_handle(cx).focus(window, cx);
    }

    fn on_search_changed(&mut self, input: &gpui_kit::Entity<InputState>, cx: &mut Context<Self>) {
        self.query = input.read(cx).value().trim().to_lowercase();
        cx.notify();
    }

    /// The root's handle, propagated when the root sets its own.
    pub fn set_weak(&mut self, weak: WeakEntity<RediffApp>) {
        self.weak = Some(weak);
    }

    /// The screen's own handle, set right after construction.
    pub fn set_weak_self(&mut self, weak: WeakEntity<Self>) {
        self.weak_self = Some(weak);
    }

    /// Remember a freshly opened folder.
    pub fn remember(&mut self, folder: PathBuf) {
        self.store.open(folder);
    }

    /// Remove a project from recents: drop it from the store and
    /// persist, then re-render so the row disappears. Purely local — it
    /// never touches the open project or the navigation stack.
    pub fn forget(&mut self, path: &Path, cx: &mut Context<Self>) {
        self.store.remove(path);
        cx.notify();
    }

    /// The recents, most recent first. Pure read — the store drops
    /// vanished directories at load, never during a render.
    fn entries(&self) -> &[PathBuf] {
        self.store.entries()
    }

    /// The recents the standing query keeps: an empty query keeps them
    /// all; otherwise the project name or its path must contain it.
    fn visible_entries(&self) -> Vec<PathBuf> {
        filter_entries(self.entries(), &self.query)
    }
}

/// The recents a query keeps, most recent first. Matching is
/// case-insensitive (the query arrives lowercased) over the project
/// name and the full path, so a directory anywhere in the path matches.
fn filter_entries(entries: &[PathBuf], query: &str) -> Vec<PathBuf> {
    if query.is_empty() {
        return entries.to_vec();
    }
    entries
        .iter()
        .filter(|path| {
            let display = path.to_string_lossy();
            display.to_lowercase().contains(query)
                || entity::display_name(path).to_lowercase().contains(query)
        })
        .cloned()
        .collect()
}

impl Render for RecentScreen {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let weak = self.weak.clone();
        let weak_self = self.weak_self.clone();
        let entries = self.visible_entries();
        let has_recents = !self.entries().is_empty();

        v_flex()
            .size_full()
            .p_4()
            .gap_4()
            .when(!has_recents, |this| {
                this.child(
                    div().flex_1().items_center().justify_center().child(
                        Empty::new().header(
                            EmptyHeader::new()
                                .title(EmptyTitle::new().child("No recent projects"))
                                .description(
                                    EmptyDescription::new()
                                        .child("Open a folder to start reviewing its branches."),
                                ),
                        ),
                    ),
                )
            })
            .when(has_recents && entries.is_empty(), |this| {
                // Recents exist but the topbar query keeps none of them —
                // a different emptiness from "never opened anything".
                this.child(
                    div().flex_1().items_center().justify_center().child(
                        Empty::new().header(
                            EmptyHeader::new()
                                .title(EmptyTitle::new().child("No matching projects"))
                                .description(
                                    EmptyDescription::new().child(format!(
                                        "No recent project matches “{}”.",
                                        self.query
                                    )),
                                ),
                        ),
                    ),
                )
            })
            .when(!entries.is_empty(), |this| {
                // A loop, not `map`: the closure is `FnOnce`, so it may move
                // the row handles into each row.
                let mut list = v_flex().gap_1();
                for (ix, path) in entries.into_iter().enumerate() {
                    list = list.child(recent_row(weak.clone(), weak_self.clone(), ix, path, cx));
                }
                this.child(div().flex_none().child(list))
            })
            .child(
                Button::new("open-folder")
                    .label("Open folder…")
                    .on_click(move |_, _, cx| {
                        if let Some(weak) = weak.as_ref() {
                            RediffApp::open_folder_dialog(weak, cx);
                        }
                    }),
            )
    }
}

/// One recent project: folder name over its path; clicking opens it. A
/// trailing remove button drops the entry from recents without opening
/// it. The handles are owned (not borrowed) — the click handlers must
/// be `'static`.
fn recent_row(
    weak: Option<WeakEntity<RediffApp>>,
    weak_self: Option<WeakEntity<RecentScreen>>,
    ix: usize,
    path: PathBuf,
    cx: &Context<RecentScreen>,
) -> impl IntoElement {
    let name = entity::display_name(&path);
    let display = path.to_string_lossy().to_string();
    let hover = cx.theme().list_hover;
    let muted = cx.theme().muted_foreground;
    let radius = cx.theme().radius;
    // The remove button carries its own copy of the path; the row's open
    // handler below captures the original.
    let remove = remove_button(weak_self, ix, path.clone());

    div()
        .id(display.clone())
        .cursor_pointer()
        .rounded(radius)
        .px_3()
        .py_2()
        .hover(move |this| this.bg(hover))
        .on_click(move |_, _, cx| {
            entity::with_weak(weak.as_ref(), cx, |app, cx| {
                app.dispatch_open_project(path.clone(), cx);
            });
        })
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_ellipsis()
                                .child(name),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(muted)
                                .text_ellipsis()
                                .child(display),
                        ),
                )
                // The wrapper occludes: it blocks the row's hitbox under
                // the button, so clicking ✕ removes without also triggering
                // the row's open handler.
                .child(div().occlude().child(remove)),
        )
}

/// The per-row remove control: a ghost icon button that drops the entry
/// from recents without opening it. The caller wraps it in an occluding
/// div so the click never reaches the row's open handler.
fn remove_button(
    weak_self: Option<WeakEntity<RecentScreen>>,
    ix: usize,
    path: PathBuf,
) -> impl IntoElement {
    Button::new(("remove-recent", ix))
        .ghost()
        .small()
        .icon(IconName::Close)
        .accessibility_label("Remove from recents")
        .tooltip("Remove from recents")
        .on_click(move |_, _, cx| {
            entity::with_weak(weak_self.as_ref(), cx, |screen, cx| {
                screen.forget(&path, cx);
            });
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_query_filters_by_name_and_path() {
        let entries = vec![
            PathBuf::from("/home/user/projects/rediff"),
            PathBuf::from("/home/user/work/api-server"),
            PathBuf::from("/opt/tools/rediff-cli"),
        ];
        // An empty query keeps the whole list, in order.
        assert_eq!(filter_entries(&entries, ""), entries);
        // The project name matches.
        assert_eq!(
            filter_entries(&entries, "api"),
            vec![PathBuf::from("/home/user/work/api-server")]
        );
        // A directory anywhere in the path matches too.
        assert_eq!(
            filter_entries(&entries, "rediff"),
            vec![
                PathBuf::from("/home/user/projects/rediff"),
                PathBuf::from("/opt/tools/rediff-cli"),
            ]
        );
        // Nothing matches.
        assert_eq!(filter_entries(&entries, "zzz"), Vec::<PathBuf>::new());
    }
}
