//! The comment controls and composers the review screen's two surfaces
//! share: the diff's thread cards and the review sheet's messages.
//!
//! One implementation rides both. The Reply/Edit/Delete row and the
//! reply and edit composers were written twice — once per surface — and
//! the two copies drifted: the sheet's control row stood gated on its
//! Reply button, so a message without one carried no Edit or Delete at
//! all, while the thread's cards carried the row whole. This module is
//! the single writing: [`comment_action_row`], [`reply_composer`], and
//! [`edit_composer`], parameterised only by [`CommentSurface`], which
//! names the handlers the controls dispatch and the ids they carry. The
//! shape, the gating, and the labels live here once — a fix lands for
//! every surface at once.

use gpui_kit::{
    Entity, InteractiveElement as _, MouseButton, WeakEntity,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Textarea, TextareaState},
        v_flex,
    },
    div,
    prelude::*,
    rems,
};

use crate::entity;

use super::{ReviewScreen, SaveComment};

/// The surface a comment's controls and composers stand on: the diff's
/// thread cards or the review sheet's messages. The surface names the
/// handlers the controls dispatch to and the ids they carry — the shape
/// is one, written once in this module.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum CommentSurface {
    /// The diff's inline thread cards.
    Thread,
    /// The review sheet's messages.
    Sheet,
}

impl CommentSurface {
    /// The id prefix the surface's control buttons carry: `thread` for
    /// the diff's cards, `review-sheet` for the sheet's messages.
    const fn id_prefix(self) -> &'static str {
        match self {
            Self::Thread => "thread",
            Self::Sheet => "review-sheet",
        }
    }

    /// The id prefix the surface's composers carry: nothing for the
    /// diff's cards (`reply-composer`), `sheet-` for the sheet's
    /// messages (`sheet-reply-composer`).
    const fn composer_prefix(self) -> &'static str {
        match self {
            Self::Thread => "",
            Self::Sheet => "sheet-",
        }
    }
}

/// The control row over one comment the reviewer can act on: **Reply**
/// stands on every comment GitHub carries — the reviewer can answer it
/// — and **Edit** and **Delete** stand on the reviewer's own alone. One
/// row, both surfaces: the diff's thread cards and the sheet's messages
/// ride it alike, so the controls never drift apart again. The row
/// stands whole — Edit and Delete are never gated on Reply's presence.
///
/// `database_id` is the comment's GitHub ID (`None` for the reviewer's
/// in-flight replies, which carry no controls); `body` is the comment's
/// current text, carried into the edit composer's prefill.
pub(super) fn comment_action_row(
    author: &str,
    my_login: Option<&str>,
    database_id: Option<u64>,
    body: &str,
    surface: CommentSurface,
    weak: Option<&WeakEntity<ReviewScreen>>,
) -> Option<gpui_kit::AnyElement> {
    let prefix = surface.id_prefix();
    // The reply control: every comment GitHub carries stands one — the
    // composer opens beneath the comment it answers.
    let reply = database_id.map(|id| {
        let weak_reply = weak.cloned();
        Button::new(format!("{prefix}-reply-{id}"))
            .debug_selector(move || format!("{prefix}-reply-{id}"))
            .ghost()
            .xsmall()
            .label("Reply")
            .tooltip("Reply to this comment on GitHub")
            .on_click(move |_, window, cx| {
                entity::with_weak(weak_reply.as_ref(), cx, move |screen, cx| match surface {
                    CommentSurface::Thread => screen.start_reply(id, window, cx),
                    CommentSurface::Sheet => screen.start_sheet_reply(id, window, cx),
                });
            })
    });
    // The edit and the withdrawal: the reviewer's own comments GitHub
    // carries alone — GitHub's controls on their own words.
    let is_mine = my_login.is_some_and(|login| author == login);
    let own = is_mine.then_some(database_id).flatten();
    let (edit, delete) = own.map_or_else(
        || (None, None),
        |id| {
            // The edit control: the composer opens beneath the comment
            // carrying its current text.
            let weak_edit = weak.cloned();
            let edit_body = body.to_owned();
            let edit = Button::new(format!("{prefix}-edit-{id}"))
                .debug_selector(move || format!("{prefix}-edit-{id}"))
                .ghost()
                .xsmall()
                .label("Edit")
                .tooltip("Edit this comment on GitHub")
                .on_click(move |_, window, cx| {
                    let edit_body = edit_body.clone();
                    entity::with_weak(weak_edit.as_ref(), cx, move |screen, cx| match surface {
                        CommentSurface::Thread => screen.start_edit(id, edit_body, window, cx),
                        CommentSurface::Sheet => {
                            screen.start_sheet_edit(id, edit_body, window, cx);
                        }
                    });
                });
            // The withdrawal: the comment leaves at once, the refusal
            // restoring it through the refetch.
            let weak_delete = weak.cloned();
            let delete = Button::new(format!("{prefix}-delete-{id}"))
                .debug_selector(move || format!("{prefix}-delete-{id}"))
                .ghost()
                .xsmall()
                .label("Delete")
                .tooltip("Delete this comment on GitHub")
                .on_click(move |_, _, cx| {
                    entity::with_weak(weak_delete.as_ref(), cx, move |screen, cx| {
                        screen.delete_thread_comment(id, cx);
                    });
                });
            (Some(edit), Some(delete))
        },
    );
    if reply.is_none() && edit.is_none() && delete.is_none() {
        return None;
    }
    Some(
        h_flex()
            .gap_1()
            .justify_end()
            .when_some(reply, gpui_kit::ParentElement::child)
            .when_some(edit, gpui_kit::ParentElement::child)
            .when_some(delete, gpui_kit::ParentElement::child)
            .into_any_element(),
    )
}

/// The reply composer beneath the comment it answers: the rich box plus
/// its controls — Save posts the reply immediately (the optimistic card
/// standing in its place), Cancel discards it. One composer, both
/// surfaces: the surface names the handlers and the ids. The composer is
/// written where it sits, never in a popup.
pub(super) fn reply_composer(
    input: Option<&Entity<TextareaState>>,
    surface: CommentSurface,
    weak: Option<&WeakEntity<ReviewScreen>>,
) -> gpui_kit::AnyElement {
    let Some(input) = input else {
        return div().into_any_element();
    };
    let prefix = surface.composer_prefix();
    let weak_cancel = weak.cloned();
    let weak_save = weak.cloned();
    let weak_action = weak.cloned();
    let cancel = Button::new(format!("{prefix}reply-cancel"))
        .debug_selector(move || format!("{prefix}reply-cancel"))
        .ghost()
        .small()
        .label("Cancel")
        .on_click(move |_, _, cx| {
            entity::with_weak(weak_cancel.as_ref(), cx, move |screen, cx| match surface {
                CommentSurface::Thread => screen.cancel_reply(cx),
                CommentSurface::Sheet => screen.cancel_sheet_reply(cx),
            });
        });
    let save = Button::new(format!("{prefix}reply-save"))
        .debug_selector(move || format!("{prefix}reply-save"))
        .small()
        .label("Reply")
        .on_click(move |_, _, cx| {
            entity::with_weak(weak_save.as_ref(), cx, move |screen, cx| match surface {
                CommentSurface::Thread => screen.save_reply(cx),
                CommentSurface::Sheet => screen.save_sheet_reply(cx),
            });
        });
    v_flex()
        .debug_selector(move || format!("{prefix}reply-composer"))
        .gap_1()
        .py_1()
        // The box's context carries the Ctrl+Enter save binding, and the
        // binding's handler lives here — local to the reply, not at the
        // app's root.
        .key_context("CommentComposer")
        .on_action(move |_: &SaveComment, _window, cx| {
            entity::with_weak(weak_action.as_ref(), cx, move |screen, cx| match surface {
                CommentSurface::Thread => screen.save_reply(cx),
                CommentSurface::Sheet => screen.save_sheet_reply(cx),
            });
        })
        // A press inside the box must not start a line selection — the
        // controls own their presses.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(Textarea::new(input).w_full().h(rems(4.)))
        .child(h_flex().gap_1().justify_end().child(cancel).child(save))
        .into_any_element()
}

/// The edit composer beneath the comment it rewrites: the rich box over
/// the comment's current text plus its controls — Save posts the edit
/// (the new body standing over the comment at once), Cancel discards it.
/// One composer, both surfaces: the surface names the handlers and the
/// ids. The composer is written where it sits, never in a popup.
pub(super) fn edit_composer(
    input: Option<&Entity<TextareaState>>,
    surface: CommentSurface,
    weak: Option<&WeakEntity<ReviewScreen>>,
) -> gpui_kit::AnyElement {
    let Some(input) = input else {
        return div().into_any_element();
    };
    let prefix = surface.composer_prefix();
    let weak_cancel = weak.cloned();
    let weak_save = weak.cloned();
    let weak_action = weak.cloned();
    let cancel = Button::new(format!("{prefix}edit-cancel"))
        .debug_selector(move || format!("{prefix}edit-cancel"))
        .ghost()
        .small()
        .label("Cancel")
        .on_click(move |_, _, cx| {
            entity::with_weak(weak_cancel.as_ref(), cx, move |screen, cx| match surface {
                CommentSurface::Thread => screen.cancel_edit(cx),
                CommentSurface::Sheet => screen.cancel_sheet_edit(cx),
            });
        });
    let save = Button::new(format!("{prefix}edit-save"))
        .debug_selector(move || format!("{prefix}edit-save"))
        .small()
        .label("Save")
        .on_click(move |_, _, cx| {
            entity::with_weak(weak_save.as_ref(), cx, move |screen, cx| match surface {
                CommentSurface::Thread => screen.save_edit(cx),
                CommentSurface::Sheet => screen.save_sheet_edit(cx),
            });
        });
    v_flex()
        .debug_selector(move || format!("{prefix}edit-composer"))
        .gap_1()
        .py_1()
        // The box's context carries the Ctrl+Enter save binding, and the
        // binding's handler lives here — local to the edit, not at the
        // app's root.
        .key_context("CommentComposer")
        .on_action(move |_: &SaveComment, _window, cx| {
            entity::with_weak(weak_action.as_ref(), cx, move |screen, cx| match surface {
                CommentSurface::Thread => screen.save_edit(cx),
                CommentSurface::Sheet => screen.save_sheet_edit(cx),
            });
        })
        // A press inside the box must not start a line selection — the
        // controls own their presses.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(Textarea::new(input).w_full().h(rems(4.)))
        .child(h_flex().gap_1().justify_end().child(cancel).child(save))
        .into_any_element()
}
