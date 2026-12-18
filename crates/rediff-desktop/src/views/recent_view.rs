//! The Recent view (§6.2): recent project directories + an Open folder
//! button. Stale entries are dropped silently by [`RecentStore::visible`].

use std::path::PathBuf;

use gpui_kit::{
    Context, FontWeight, WeakEntity,
    component::{
        ActiveTheme as _, Icon, IconName, Sizable as _,
        button::{Button, ButtonVariants as _},
        empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle},
        h_flex, v_flex,
    },
    div,
    prelude::*,
};

use crate::{app::RediffApp, entity, screens::recent::RecentScreen};

pub fn render(screen: &RecentScreen, cx: &Context<RecentScreen>) -> impl gpui_kit::IntoElement {
    let weak = screen.weak.clone();
    let weak_self = screen.weak_self.clone();
    let entries = screen.entries().to_vec();

    v_flex()
        .size_full()
        .p_4()
        .gap_4()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(Icon::new(IconName::Folder).size_5())
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::MEDIUM)
                        .child("Rediff"),
                ),
        )
        .when(entries.is_empty(), |this| {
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

/// One recent project: folder name over its path; clicking opens it. A
/// trailing remove button drops the entry from recents without opening it
/// (§5.5). The handles are owned (not borrowed) — the click handlers must
/// be `'static`.
fn recent_row(
    weak: Option<WeakEntity<RediffApp>>,
    weak_self: Option<WeakEntity<RecentScreen>>,
    ix: usize,
    path: PathBuf,
    cx: &Context<RecentScreen>,
) -> impl gpui_kit::IntoElement {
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

/// The per-row remove control (§5.5): a ghost icon button that drops the
/// entry from recents without opening it. The caller wraps it in an
/// occluding div so the click never reaches the row's open handler.
fn remove_button(
    weak_self: Option<WeakEntity<RecentScreen>>,
    ix: usize,
    path: PathBuf,
) -> impl gpui_kit::IntoElement {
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
