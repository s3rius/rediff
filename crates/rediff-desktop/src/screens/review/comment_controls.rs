//! The comment controls and composers the review screen's surfaces
//! share: the diff's thread cards, the review sheet's messages, the
//! inline draft beneath a commented line, and the overview sheet's
//! conversation box.
//!
//! One implementation rides every surface. The Reply/Edit/Delete row,
//! the copy control, and the composers were written once per surface —
//! and the copies drifted: the sheet's control row stood gated on its
//! Reply button, so a message without one carried no Edit or Delete at
//! all, while the thread's cards carried the row whole. This module is
//! the single writing: [`comment_action_row`], [`comment_copy_control`],
//! [`draft_composer`], [`reply_composer`], and [`edit_composer`],
//! parameterised only by
//! [`CommentSurface`], which names the handlers the controls dispatch
//! and the ids they carry. The shape, the gating, and the labels live
//! here once — a fix lands for every surface at once.
//!
//! Every composer's box is one [`CommentInput`](super::comment_input::CommentInput)
//! — the Write/Preview input the whole page rides — so the tabs, the
//! focus-driven expansion, and the Markdown preview stand alike on the
//! draft, the reply, the edit, and the conversation's comment.

use std::rc::Rc;

use gpui_kit::{
    App, Entity, InteractiveElement as _, MouseButton, WeakEntity,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
        h_flex, v_flex,
    },
    div,
    prelude::*,
};

use crate::entity;

use super::{CommentInput, ReviewScreen, SaveComment};

/// The surface a comment's controls and composers stand on: the diff's
/// thread cards, the review sheet's messages, or the overview sheet's
/// conversation comments. The surface names the handlers the controls
/// dispatch to and the ids they carry — the shape is one, written once
/// in this module.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum CommentSurface {
    /// The diff's inline thread cards.
    Thread,
    /// The review sheet's messages.
    Sheet,
    /// The overview sheet's conversation comments — posted on the
    /// request itself rather than on a line of its diff.
    Overview,
}

impl CommentSurface {
    /// The id prefix the surface's control buttons carry: `thread` for
    /// the diff's cards, `review-sheet` for the sheet's messages,
    /// `overview` for the conversation's.
    const fn id_prefix(self) -> &'static str {
        match self {
            Self::Thread => "thread",
            Self::Sheet => "review-sheet",
            Self::Overview => "overview",
        }
    }

    /// The id prefix the surface's composers carry: nothing for the
    /// diff's cards (`reply-composer`), `sheet-` for the sheet's
    /// messages (`sheet-reply-composer`), `overview-` for the
    /// conversation's (`overview-edit-composer`).
    const fn composer_prefix(self) -> &'static str {
        match self {
            Self::Thread => "",
            Self::Sheet => "sheet-",
            Self::Overview => "overview-",
        }
    }

    /// Whether the surface's comments carry a reply control: the
    /// diff's thread cards' and the review sheet's do — every comment
    /// GitHub carries stands one — while the conversation's carry
    /// none: the conversation is flat, GitHub offers no reply there,
    /// and the overview sheet's comment box answers anew.
    const fn carries_reply(self) -> bool {
        !matches!(self, Self::Overview)
    }
}

/// The control row over one comment the reviewer can act on: **Reply**
/// stands on every comment GitHub carries — the reviewer can answer it
/// — and **Edit** and **Delete** stand on the reviewer's own alone. One
/// row, every surface: the diff's thread cards, the sheet's messages,
/// and the conversation's comments ride it alike, so the controls
/// never drift apart again. The row stands whole — Edit and Delete are
/// never gated on Reply's presence. The conversation's comments carry
/// no Reply: the conversation is flat, and the overview sheet's
/// comment box answers anew. The copy control stands elsewhere — at the
/// comment's top, on [`comment_copy_control`].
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
    // composer opens beneath the comment it answers. The conversation's
    // carry none: the conversation is flat, and the overview sheet's
    // comment box answers anew.
    let reply = if surface.carries_reply() {
        database_id.map(|id| {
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
                        // The conversation carries no reply — the row
                        // never stands one; the arm stands for the
                        // match's exhaustiveness alone.
                        CommentSurface::Overview => {}
                    });
                })
        })
    } else {
        None
    };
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
                        CommentSurface::Overview => {
                            screen.start_overview_edit(id, edit_body, window, cx);
                        }
                    });
                });
            // The withdrawal: the comment leaves at once, the refusal
            // restoring it through the refetch. The conversation's
            // comments withdraw from the conversation's own store.
            let weak_delete = weak.cloned();
            let delete = Button::new(format!("{prefix}-delete-{id}"))
                .debug_selector(move || format!("{prefix}-delete-{id}"))
                .ghost()
                .xsmall()
                .label("Delete")
                .tooltip("Delete this comment on GitHub")
                .on_click(move |_, _, cx| {
                    entity::with_weak(weak_delete.as_ref(), cx, move |screen, cx| match surface {
                        CommentSurface::Overview => {
                            screen.delete_conversation_comment(id, cx);
                        }
                        CommentSurface::Thread | CommentSurface::Sheet => {
                            screen.delete_thread_comment(id, cx);
                        }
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

/// The copy control over one comment GitHub carries: the comment's own
/// text rides to the clipboard at one click — the shared copy control's
/// own shape and its "Copied!" receipt. It stands at the comment's top,
/// at the author line's right — the code block's copy riding the
/// block's own corner — while the Reply/Edit/Delete row stands beneath
/// the body. Whose words they are makes no difference: the text is the
/// comment's to carry.
pub(super) fn comment_copy_control(
    database_id: Option<u64>,
    body: &str,
    surface: CommentSurface,
) -> Option<gpui_kit::AnyElement> {
    let prefix = surface.id_prefix();
    database_id.map(|id| {
        crate::ui::copy::copy_button(
            format!("{prefix}-copy-{id}"),
            body.to_owned(),
            "Copy this comment",
        )
        .into_any_element()
    })
}

/// The composer box: the [`CommentInput`] over its Cancel and primary
/// buttons — the shape every composer rides, written once. The input
/// brings its own Write/Preview tabs and the focus-driven expansion;
/// the box stands the controls and the save binding around it. The
/// box's context carries the Ctrl+Enter save binding, and the binding's
/// handler lives here — local to the composer, not at the app's root.
/// A press inside the box must not start a line selection — the
/// controls own their presses.
///
/// `id_base` names the composer's ids and selector (`comment`,
/// `reply`, `sheet-reply`, `edit`, …); `save_label` is the primary
/// button's word. `cancel` and `save` dispatch the handlers through
/// the handles the caller owns — they ride the button and the binding
/// alike, one handler per door.
pub(super) fn composer_box(
    id_base: &str,
    input: &Entity<CommentInput>,
    save_label: &'static str,
    cancel: impl Fn(&mut App) + 'static,
    save: impl Fn(&mut App) + 'static,
) -> gpui_kit::AnyElement {
    let cancel_id = format!("{id_base}-cancel");
    let save_id = format!("{id_base}-save");
    let selector = format!("{id_base}-composer");
    let cancel_button = Button::new(cancel_id.clone())
        .debug_selector(move || cancel_id)
        .ghost()
        .small()
        .label("Cancel")
        .on_click(move |_, _, cx| cancel(cx));
    // The save handler rides the button and the Ctrl+Enter binding
    // alike: one handler, two doors in — it stands shared between them.
    let save = Rc::new(save);
    let button_save = Rc::clone(&save);
    let action_save = Rc::clone(&save);
    let save_button = Button::new(save_id.clone())
        .debug_selector(move || save_id)
        .small()
        .label(save_label)
        .on_click(move |_, _, cx| button_save(cx));
    v_flex()
        .debug_selector(move || selector)
        .gap_1()
        .py_1()
        .key_context("CommentComposer")
        .on_action(move |_: &SaveComment, _window, cx| action_save(cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(input.clone())
        .child(
            h_flex()
                .gap_1()
                .justify_end()
                .child(cancel_button)
                .child(save_button),
        )
        .into_any_element()
}

/// The inline draft composer beneath the line being commented: the
/// rich box plus its controls — a comment is written where it sits,
/// never in a popup. Save writes the store, Cancel discards the draft.
pub(super) fn draft_composer(
    input: &Entity<CommentInput>,
    weak: Option<&WeakEntity<ReviewScreen>>,
) -> gpui_kit::AnyElement {
    let weak_cancel = weak.cloned();
    let weak_save = weak.cloned();
    composer_box(
        "comment",
        input,
        "Save",
        move |cx| {
            entity::with_weak(weak_cancel.as_ref(), cx, ReviewScreen::cancel_draft);
        },
        move |cx| {
            entity::with_weak(weak_save.as_ref(), cx, ReviewScreen::save_draft);
        },
    )
}

/// The reply composer beneath the comment it answers: the rich box plus
/// its controls — Save posts the reply immediately (the optimistic card
/// standing in its place), Cancel discards it. One composer, every
/// surface that carries a reply: the surface names the handlers and
/// the ids. The composer is written where it sits, never in a popup.
pub(super) fn reply_composer(
    input: Option<&Entity<CommentInput>>,
    surface: CommentSurface,
    weak: Option<&WeakEntity<ReviewScreen>>,
) -> gpui_kit::AnyElement {
    let Some(input) = input else {
        return div().into_any_element();
    };
    let id_base = format!("{}reply", surface.composer_prefix());
    let weak_cancel = weak.cloned();
    let weak_save = weak.cloned();
    composer_box(
        &id_base,
        input,
        "Reply",
        move |cx| {
            entity::with_weak(weak_cancel.as_ref(), cx, |screen, cx| match surface {
                CommentSurface::Thread => screen.cancel_reply(cx),
                CommentSurface::Sheet => screen.cancel_sheet_reply(cx),
                // The conversation carries no reply composer — the
                // arm stands for the match's exhaustiveness alone.
                CommentSurface::Overview => {}
            });
        },
        move |cx| {
            entity::with_weak(weak_save.as_ref(), cx, |screen, cx| match surface {
                CommentSurface::Thread => screen.save_reply(cx),
                CommentSurface::Sheet => screen.save_sheet_reply(cx),
                CommentSurface::Overview => {}
            });
        },
    )
}

/// The edit composer beneath the comment it rewrites: the rich box over
/// the comment's current text plus its controls — Save posts the edit
/// (the new body standing over the comment at once), Cancel discards it.
/// One composer, every surface: the surface names the handlers and the
/// ids. The composer is written where it sits, never in a popup.
pub(super) fn edit_composer(
    input: Option<&Entity<CommentInput>>,
    surface: CommentSurface,
    weak: Option<&WeakEntity<ReviewScreen>>,
) -> gpui_kit::AnyElement {
    let Some(input) = input else {
        return div().into_any_element();
    };
    let id_base = format!("{}edit", surface.composer_prefix());
    let weak_cancel = weak.cloned();
    let weak_save = weak.cloned();
    composer_box(
        &id_base,
        input,
        "Save",
        move |cx| {
            entity::with_weak(weak_cancel.as_ref(), cx, |screen, cx| match surface {
                CommentSurface::Thread => screen.cancel_edit(cx),
                CommentSurface::Sheet => screen.cancel_sheet_edit(cx),
                CommentSurface::Overview => screen.cancel_overview_edit(cx),
            });
        },
        move |cx| {
            entity::with_weak(weak_save.as_ref(), cx, |screen, cx| match surface {
                CommentSurface::Thread => screen.save_edit(cx),
                CommentSurface::Sheet => screen.save_sheet_edit(cx),
                CommentSurface::Overview => screen.save_overview_edit(cx),
            });
        },
    )
}
