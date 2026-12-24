//! The comment side of the review screen: the reviewer's comments on
//! diff ranges, the outdated judgement, the inline composer, and the
//! jump a sidebar row or a toast's action rides. Comments belong to one
//! review alone (the target's file on disk) and never cross reviews;
//! each one carries the content of its lines as it stood at write time,
//! so a split that moves the content marks the comment outdated instead
//! of letting it read as current.
//!
//! The store itself lives in the [`feedback store`](super::feedback):
//! this file is the screen's orchestration around it — the composer's
//! window-bound stands, the persistence's toast, the jump's navigation,
//! and the flash's timer. The comment's own shape
//! ([`DiffComment`](crate::comments::DiffComment)), its identity
//! ([`comment_id`](crate::comments::comment_id)), and its clipboard
//! formatting live in [`crate::comments`] beside the store.

use std::time::Duration;

use gpui_kit::{
    AppContext as _, Context, Focusable as _, WeakEntity, Window,
    component::{
        diff::{DiffLinePosition, DiffSide},
        input::TextareaState,
    },
};

use crate::{app::Toast, comments};

use super::{ReviewScreen, feedback, feedback::DraftComment};

/// How long a jumped-to comment's card stays flashed before it lapses —
/// a moment, long enough for the eye to catch it among the diff's lines.
const COMMENT_FLASH: Duration = Duration::from_millis(1500);

impl ReviewScreen {
    /// Recompute the outdated verdicts over the whole store: each
    /// comment's stored line content against the split's current content
    /// at its range. A comment whose lines no longer resolve — the file
    /// left the split, the lines moved — is outdated; so is one whose
    /// lines read differently. The set drives the cards' warning tag,
    /// the sidebar rows, and the copy control's filter.
    ///
    /// A no-op until the split lands: comments load before the first
    /// result, and there is nothing to judge them against yet — the
    /// outcome refreshes them the moment the chunks arrive.
    pub(super) fn refresh_comment_outdated(&mut self, cx: &mut Context<Self>) {
        let Some(chunks) = self.diff_view.chunks() else {
            return;
        };
        self.feedback.refresh_comment_outdated(chunks);
        cx.notify();
    }

    /// Save the comment over a diff range: the store's entry for it is
    /// replaced, a new one pushed; an empty text removes it. The
    /// write-time content stamp and the reviewer's face ride the store;
    /// every change lands on disk right away — closing the app keeps
    /// the comments — and the verdicts recompute behind it.
    pub(super) fn save_comment(
        &mut self,
        path: String,
        side: DiffSide,
        start: usize,
        end: usize,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        self.feedback.save_comment(
            path,
            side,
            start,
            end,
            text,
            self.diff_view.chunks().map(Vec::as_slice),
            &self.reviewer,
        );
        // Every change lands on disk right away: closing the app keeps
        // the comments.
        self.persist_comments(cx);
        self.refresh_comment_outdated(cx);
        cx.notify();
    }

    /// Read the review's stored comments back: the file derives from the
    /// repo and the target, so reopening the same review reads the same
    /// comments — this review's alone. A re-dispatch of the same review
    /// keeps what is on screen — between loads the in-memory store is
    /// authoritative.
    pub(super) fn load_stored_comments(&mut self) {
        let repo = self.repo_root.clone();
        let Some(path) = comments::file_for(&repo, &self.target) else {
            return;
        };
        self.feedback.note_comment_path(path);
    }

    /// Write the store to its file. A failed write is surfaced: losing
    /// a comment silently is the one outcome this store exists to
    /// prevent. With no path — an unknown identity or no data directory
    /// — comments live in memory alone and nothing warns.
    pub(super) fn persist_comments(&self, cx: &mut Context<Self>) {
        let Some(path) = self.feedback.comment_path() else {
            return;
        };
        if !comments::save(path, self.feedback.comments()) {
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "could not write the comments file — the comments will not survive closing the app",
                cx,
            );
        }
    }

    /// The comments eligible for the clipboard: this review's own — the
    /// store the target's file loaded — minus the outdated ones. Never
    /// global: another review's comments are not in this store to begin
    /// with, and a comment whose lines moved is not worth copying.
    pub(super) fn copyable_comments(&self) -> Vec<&comments::DiffComment> {
        self.feedback
            .comments()
            .iter()
            .filter(|comment| !self.feedback.is_comment_outdated(comment))
            .collect()
    }

    /// This review's copyable comments as clipboard text with their
    /// positions.
    pub(super) fn current_comments_clipboard(&self) -> String {
        comments::comments_clipboard(self.copyable_comments())
    }

    /// Open the inline composer over a diff range: the view draws its box
    /// beneath the range's last line. An existing comment over the same
    /// range pre-fills the box — editing is the composer again, never a
    /// popup. A draft standing elsewhere is replaced.
    pub(super) fn start_comment(
        &mut self,
        path: String,
        side: DiffSide,
        start: usize,
        end: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = self
            .feedback
            .comment_at(&path, side, start, end)
            .map_or_default(|comment| comment.text.clone());
        let input =
            cx.new(|cx| TextareaState::new(window, cx).placeholder("What should change here?"));
        if !existing.is_empty() {
            input.update(cx, |state, cx| {
                state.set_value(existing.as_str(), window, cx);
            });
        }
        input.focus_handle(cx).focus(window, cx);
        self.feedback.open_draft(DraftComment {
            path,
            side,
            start,
            end,
            input,
        });
        cx.notify();
    }

    /// Save the draft: the box's text replaces the store's entry for the
    /// range; an empty text discards the comment. The composer closes
    /// either way.
    pub(super) fn save_draft(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.feedback.take_draft() else {
            return;
        };
        let text = draft.input.read(cx).value().to_string();
        self.save_comment(draft.path, draft.side, draft.start, draft.end, &text, cx);
    }

    /// Discard the open composer without saving.
    pub(super) fn cancel_draft(&mut self, cx: &mut Context<Self>) {
        self.feedback.close_draft();
        cx.notify();
    }

    /// A sidebar comment row was clicked: travel to the comment — select
    /// the patch that carries the commented line's change, then scroll
    /// the diff to the range's last line, the line the card rides. The
    /// patch is the one whose own edits mark the line, not merely the
    /// first that renders the file: a file scattered over several
    /// patches renders whole in each, so "first patch mentioning the
    /// path" would land on the wrong one. A patch the Tests filter hides
    /// cannot be selected: the row simply does not travel.
    pub(super) fn jump_to_comment(
        &mut self,
        path: &str,
        side: DiffSide,
        start: usize,
        end: usize,
        cx: &mut Context<Self>,
    ) {
        // Rows are positions in the searchable set — the same set the
        // sidebar lists.
        let visible = self.searchable_chunk_indices(cx);
        let chunk_of = |ix: usize| {
            self.diff_view
                .chunks()
                .and_then(|chunks| chunks.get(ix))
                .map(|chunk| chunk.diff.as_str())
        };
        // The patch whose own edits mark a line of the range: the one
        // the comment spoke to a change.
        let owner = visible.iter().copied().find(|&ix| {
            chunk_of(ix).is_some_and(|diff| feedback::marks_change(diff, path, side, start, end))
        });
        // Fallback: the first patch rendering the file at all — a
        // comment on unchanged context has no owning change, and any
        // patch showing the line will do.
        let chunk_ix = owner.or_else(|| {
            visible
                .iter()
                .copied()
                .find(|&ix| chunk_of(ix).is_some_and(|diff| diff.contains(path)))
        });
        if let Some(ix) = chunk_ix
            && let Some(row) = visible.iter().position(|&stack| stack == ix)
        {
            self.select_chunk(row, cx);
        }
        // Scroll to the anchor line — the range's last line, where the
        // card stands. A line the installed view does not carry (the
        // patch hides it) simply does not scroll.
        let position = DiffLinePosition::new(path, side, end);
        let diff_state = self.diff_view.diff_state();
        diff_state.update(cx, move |state, cx| {
            if state.has_line(&position) {
                state.scroll_to_line(position, cx);
            }
        });
        // The card the jump landed on flashes for a moment so the eye
        // catches it; a timer lets the flag lapse, a newer jump
        // superseding it — the comparison keeps an older timer from
        // wiping the fresh flash.
        self.comment_flash = Some(comments::comment_id(path, side, start, end));
        let flash = self.comment_flash.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            cx.background_executor().timer(COMMENT_FLASH).await;
            let Some(screen) = this.upgrade() else {
                return;
            };
            screen.update(cx, |screen, cx| {
                if screen.comment_flash.as_ref() == flash.as_ref() {
                    screen.comment_flash = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
}
