//! The comment side of the review screen: the reviewer's comments on diff
//! ranges — the store, its persistence, and the inline composer. The
//! comment's own shape ([`DiffComment`](crate::comments::DiffComment))
//! and its clipboard formatting live in [`crate::comments`] beside the
//! file they ride.

use gpui_kit::{
    AppContext as _, Context, Entity, Focusable as _, Window,
    component::{diff::DiffSide, input::TextareaState},
};

use crate::{app::Toast, comments};

use super::ReviewScreen;

/// The inline composer's draft: the range being commented and the box
/// that collects the text. The composer rides the annotation beneath the
/// range's last line — a comment is written where it sits, never in a
/// popup.
pub(super) struct DraftComment {
    pub path: String,
    pub side: DiffSide,
    pub start: usize,
    pub end: usize,
    pub input: Entity<TextareaState>,
}

impl ReviewScreen {
    /// The comment covering a diff range, if any: the composer pre-fills
    /// from it, and the card renders its text.
    pub(super) fn comment_at(
        &self,
        path: &str,
        side: DiffSide,
        start: usize,
        end: usize,
    ) -> Option<&comments::DiffComment> {
        self.comments
            .iter()
            .find(|comment| comment.covers(path, side, start, end))
    }

    /// Save the comment over a diff range: the store's entry for it is
    /// replaced, a new one pushed; an empty text removes it. The store
    /// spans every chunk of the split — switching chunks keeps it, and
    /// each chunk's view renders the comments its lines carry.
    pub(super) fn save_comment(
        &mut self,
        path: String,
        side: DiffSide,
        start: usize,
        end: usize,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let text = text.trim().to_owned();
        match self
            .comments
            .iter()
            .position(|comment| comment.covers(&path, side, start, end))
        {
            Some(ix) if text.is_empty() => {
                self.comments.remove(ix);
            }
            Some(ix) => self.comments[ix].text = text,
            None if !text.is_empty() => {
                self.comments.push(comments::DiffComment {
                    path,
                    side,
                    start,
                    end,
                    text,
                });
            }
            None => {}
        }
        // Every change lands on disk right away: closing the app keeps
        // the comments.
        self.persist_comments(cx);
        cx.notify();
    }

    /// Read the review's stored comments back: the file derives from the
    /// repo and the target, so reopening the same review reads the same
    /// comments. A re-dispatch of the same review keeps what is on screen
    /// — between loads the in-memory store is authoritative.
    pub(super) fn load_stored_comments(&mut self) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let Some(path) = comments::file_for(&repo, &self.target) else {
            return;
        };
        if self.comment_path.as_deref() == Some(path.as_path()) {
            return;
        }
        self.comment_path = Some(path);
        self.read_stored_comments();
    }

    /// Read the file at the screen's comment path into the store.
    pub(super) fn read_stored_comments(&mut self) {
        let Some(path) = self.comment_path.clone() else {
            return;
        };
        self.comments = comments::load(&path);
    }

    /// Write the store to its file. A failed write is surfaced: losing a
    /// comment silently is the one outcome this store exists to prevent.
    /// With no path — an unknown identity or no data directory — comments
    /// live in memory alone and nothing warns.
    fn persist_comments(&self, cx: &mut Context<Self>) {
        let Some(path) = self.comment_path.as_ref() else {
            return;
        };
        if !comments::save(path, &self.comments) {
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "could not write the comments file — the comments will not survive closing the app",
                cx,
            );
        }
    }

    /// Every comment as clipboard text with its position.
    pub(super) fn all_comments_clipboard(&self) -> String {
        comments::comments_clipboard(&self.comments)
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
        self.draft = Some(DraftComment {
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
        let Some(draft) = self.draft.take() else {
            return;
        };
        let text = draft.input.read(cx).value().to_string();
        self.save_comment(draft.path, draft.side, draft.start, draft.end, &text, cx);
    }

    /// Discard the open composer without saving.
    pub(super) fn cancel_draft(&mut self, cx: &mut Context<Self>) {
        self.draft = None;
        cx.notify();
    }
}
