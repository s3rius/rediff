//! The Recent view (§6.2): recent project directories + an Open folder
//! button. Stale entries are dropped silently by [`RecentStore::visible`].

use std::path::PathBuf;

use gpui_kit::{
    Context, Entity, FontWeight, WeakEntity, div, prelude::*,
    component::{
        ActiveTheme as _, Icon, IconName, button::Button,
        empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle},
        h_flex, v_flex,
    },
};

use crate::{app::RediffApp, screens::recent::RecentScreen};

pub fn render(
    recent: &Entity<RecentScreen>,
    weak: Option<WeakEntity<RediffApp>>,
    cx: &mut Context<RediffApp>,
) -> impl IntoElement {
    let weak_rows = recent.downgrade();
    // `visible` drops vanished directories (and rewrites the file) — copy
    // the survivors out so the rows borrow nothing.
    let entries = recent.update(cx, |recent, _| recent.visible_entries());

    v_flex()
        .size_full()
        .p_4()
        .gap_4()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(Icon::new(IconName::Folder).size_5())
                .child(div().text_lg().font_weight(FontWeight::MEDIUM).child("Rediff")),
        )
        .when(entries.is_empty(), |this| {
            this.child(
                div()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .child(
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
            for path in entries {
                list = list.child(recent_row(weak_rows.clone(), path, cx));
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

/// One recent project: folder name over its path; clicking opens it.
/// The handle is owned (not borrowed) — the click handler must be `'static`.
fn recent_row(
    weak: WeakEntity<RecentScreen>,
    path: PathBuf,
    cx: &Context<RediffApp>,
) -> impl IntoElement {
    let name = path
        .file_name()
        .map_or_else(|| path.to_string_lossy().to_string(), |name| name.to_string_lossy().to_string());
    let display = path.to_string_lossy().to_string();
    let hover = cx.theme().list_hover;
    let muted = cx.theme().muted_foreground;
    let radius = cx.theme().radius;

    div()
        .id(display.clone())
        .cursor_pointer()
        .rounded(radius)
        .px_3()
        .py_2()
        .hover(move |this| this.bg(hover))
        .on_click(move |_, _, cx| {
            if let Some(screen) = weak.upgrade() {
                screen.update(cx, |screen, cx| {
                    screen.dispatch_open_project(path.clone(), cx);
                });
            }
        })
        .child(
            v_flex()
                .child(div().font_weight(FontWeight::MEDIUM).child(name))
                .child(div().text_sm().text_color(muted).child(display)),
        )
}