//! The comment side of the review screen: the reviewer's comments on
//! diff ranges — the store, its persistence, the outdated judgement,
//! and the inline composer. Comments belong to one review alone (the
//! target's file on disk) and never cross reviews; each one carries the
//! content of its lines as it stood at write time, so a split that
//! moves the content marks the comment outdated instead of letting it
//! read as current. The comment's own shape
//! ([`DiffComment`](crate::comments::DiffComment)), its identity
//! ([`comment_id`](crate::comments::comment_id)), and its clipboard
//! formatting live in [`crate::comments`] beside the store.

use std::time::Duration;

use gpui_kit::{
    AppContext as _, Context, Entity, Focusable as _, WeakEntity, Window,
    component::{
        diff::{DiffFile, DiffLinePosition, DiffSide},
        input::TextareaState,
    },
};

use crate::{app::Toast, comments};

use super::ReviewScreen;

/// How long a jumped-to comment's card stays flashed before it lapses —
/// a moment, long enough for the eye to catch it among the diff's lines.
const COMMENT_FLASH: Duration = Duration::from_millis(1500);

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

    /// Whether a comment is outdated: its covered lines no longer read
    /// as they did when it was written. The verdict set is recomputed
    /// whenever the store or the split changes — see
    /// [`refresh_comment_outdated`](Self::refresh_comment_outdated).
    pub(super) fn is_comment_outdated(&self, comment: &comments::DiffComment) -> bool {
        self.comment_outdated.contains(&comments::comment_id(
            &comment.path,
            comment.side,
            comment.start,
            comment.end,
        ))
    }

    /// The current content of the lines a comment covers, resolved from
    /// the split's raw chunk diffs: the first chunk carrying the file
    /// whose lines on the comment's side span the range completely wins,
    /// and its lines — each without its ending — join into the string
    /// [`comments::lines_content`] compares against. `None` when no
    /// chunk carries the whole range: the file left the split, or the
    /// lines moved past it.
    ///
    /// The raw chunk diffs are the source, not the installed view: the
    /// Tests filter slices hunks out of the install without touching a
    /// line's content, and a comment must keep its verdict across chunk
    /// switches and filter changes alike.
    fn resolve_comment_content(
        chunks: &[rediff_core::SplitChunk],
        path: &str,
        side: DiffSide,
        start: usize,
        end: usize,
    ) -> Option<String> {
        for chunk in chunks {
            // The cheap pre-filter: a chunk that never mentions the path
            // cannot carry its file — skip the parse.
            if !chunk.diff.contains(path) {
                continue;
            }
            let Ok(files) = DiffFile::parse(&chunk.diff) else {
                continue;
            };
            let Some(file) = files.iter().find(|file| file.path().as_str() == path) else {
                continue;
            };
            let wanted = (start..=end).collect::<Vec<_>>();
            let mut content: Vec<String> = Vec::new();
            for (position, text) in file.source_lines() {
                if position.side() == side && wanted.contains(&position.line()) {
                    content.push(text.to_string());
                }
            }
            // Every line of the range must resolve on this chunk's
            // rendering — a partial hit is another chunk's business.
            if content.len() == wanted.len() {
                return Some(comments::lines_content(content));
            }
        }
        None
    }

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
        let Some(chunks) = self.chunks.as_ref() else {
            return;
        };
        let outdated = self
            .comments
            .iter()
            .filter(|comment| {
                let current = Self::resolve_comment_content(
                    chunks,
                    &comment.path,
                    comment.side,
                    comment.start,
                    comment.end,
                );
                // Unresolved or different content: the line the comment
                // sat on is no longer the line it spoke to.
                current.as_deref() != Some(comment.line_content.as_str())
            })
            .map(|comment| {
                comments::comment_id(&comment.path, comment.side, comment.start, comment.end)
            })
            .collect();
        self.comment_outdated = outdated;
        cx.notify();
    }

    /// Save the comment over a diff range: the store's entry for it is
    /// replaced, a new one pushed; an empty text removes it. A written
    /// comment stamps the lines' current content as it stands — the
    /// baseline its outdated verdict is judged against later — and the
    /// reviewer's face: the author name and avatar from the session's
    /// identity. The store spans every chunk of the split — switching
    /// chunks keeps it, and each chunk's view renders the comments its
    /// lines carry.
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
                // The comment goes; GitHub may still carry it. A
                // published one queues its deletion — its ID deletes
                // directly, the rest the publish matches by file,
                // anchor, and text. An unpublished one was never
                // GitHub's to delete: the store simply loses it.
                let removed = self.comments.remove(ix);
                if removed.published {
                    self.pending_deletions.push(comments::PendingDeletion {
                        path: removed.path,
                        side: removed.side,
                        start: removed.start,
                        end: removed.end,
                        text: removed.text,
                        // The face and the baseline ride the queue: a
                        // restoration rebuilds the comment whole.
                        line_content: removed.line_content,
                        author: removed.author,
                        avatar_url: removed.avatar_url,
                        github_id: removed.github_id,
                    });
                }
            }
            Some(ix) => self.comments[ix].text = text,
            None if !text.is_empty() => {
                // The lines' content at write time: resolved from the
                // split's raw diffs, the same source the verdict reads.
                // Unresolvable (no split yet) stamps empty — the next
                // refresh judges it then.
                let line_content = self
                    .chunks
                    .as_ref()
                    .and_then(|chunks| {
                        Self::resolve_comment_content(chunks, &path, side, start, end)
                    })
                    .unwrap_or_default();
                self.comments.push(comments::DiffComment {
                    path,
                    side,
                    start,
                    end,
                    text,
                    line_content,
                    // The reviewer's face at write time — the name and
                    // the avatar the session's identity carries. The
                    // comment is new: GitHub does not carry it yet, and
                    // carries no ID of it.
                    author: self.reviewer.display_name(),
                    avatar_url: self.reviewer.avatar(),
                    published: false,
                    github_id: None,
                });
            }
            None => {}
        }
        // Every change lands on disk right away: closing the app keeps
        // the comments.
        self.persist_comments(cx);
        self.refresh_comment_outdated(cx);
        cx.notify();
    }

    /// Restore the pending deletion `ix`: the deleted comment goes back
    /// into the store — GitHub still carries it until a publish lands,
    /// so it returns published, its ID and its face and its baseline
    /// whole — and leaves the queue. A comment standing over the same
    /// range already: the queue entry drops without a second copy — the
    /// store holds one comment per range, and the reviewer re-wrote it
    /// in the meantime.
    pub(super) fn restore_deletion(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix >= self.pending_deletions.len() {
            return;
        }
        let deletion = self.pending_deletions.remove(ix);
        let standing = self.comments.iter().any(|comment| {
            comment.covers(&deletion.path, deletion.side, deletion.start, deletion.end)
        });
        if !standing {
            self.comments.push(comments::DiffComment {
                path: deletion.path,
                side: deletion.side,
                start: deletion.start,
                end: deletion.end,
                text: deletion.text,
                line_content: deletion.line_content,
                author: deletion.author,
                avatar_url: deletion.avatar_url,
                // GitHub carries the comment until a publish lands:
                // the restoration returns it to the published ranks.
                published: true,
                github_id: deletion.github_id,
            });
        }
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
        if self.comment_path.as_deref() == Some(path.as_path()) {
            return;
        }
        self.comment_path = Some(path);
        self.read_stored_comments();
    }

    /// Read the file at the screen's comment path into the store — the
    /// comments and the deletions GitHub may still carry alike.
    pub(super) fn read_stored_comments(&mut self) {
        let Some(path) = self.comment_path.clone() else {
            return;
        };
        let (comments, pending_deletions) = comments::load(&path);
        self.comments = comments;
        self.pending_deletions = pending_deletions;
    }

    /// Write the store to its file — the comments and the deletion
    /// queue alike. A failed write is surfaced: losing a comment
    /// silently is the one outcome this store exists to prevent. With
    /// no path — an unknown identity or no data directory — comments
    /// live in memory alone and nothing warns.
    pub(super) fn persist_comments(&self, cx: &mut Context<Self>) {
        let Some(path) = self.comment_path.as_ref() else {
            return;
        };
        if !comments::save(path, &self.comments, &self.pending_deletions) {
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
        self.comments
            .iter()
            .filter(|comment| !self.is_comment_outdated(comment))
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
            self.chunks
                .as_ref()
                .and_then(|chunks| chunks.get(ix))
                .map(|chunk| chunk.diff.as_str())
        };
        // The patch whose own edits mark a line of the range: the one
        // the comment spoke to a change.
        let owner = visible.iter().copied().find(|&ix| {
            chunk_of(ix).is_some_and(|diff| marks_change(diff, path, side, start, end))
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
        let diff_state = self.diff_state.clone();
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

/// Whether `diff` marks one of `start..=end` on `side` as one of its own
/// changes — an added line on the modified side, a deleted one on the
/// original — in the section for `path`. The patch that owns a change
/// marks it; the patches that merely render the line as context (a file
/// scattered over several patches renders whole in each) do not. Pure
/// text surgery over the unified-diff shape: the `@@` header seeds the
/// two line counters, a context line advances both, a `-` the original
/// and a `+` the modified.
fn marks_change(diff: &str, path: &str, side: DiffSide, start: usize, end: usize) -> bool {
    let mut in_section = false;
    let mut old_line = 0;
    let mut new_line = 0;
    for raw in diff.lines() {
        if let Some(header) = raw.strip_prefix("diff --git ") {
            in_section = header.contains(path);
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some(rest) = raw.strip_prefix("@@ ") {
            // `@@ -old_start[,old_count] +new_start[,new_count] @@`
            let mut parts = rest.split(' ');
            if let Some(o) = parts.next().and_then(|p| p.strip_prefix('-')) {
                old_line = o
                    .split(',')
                    .next()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
            }
            if let Some(n) = parts.next().and_then(|p| p.strip_prefix('+')) {
                new_line = n
                    .split(',')
                    .next()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
            }
            continue;
        }
        if raw.starts_with('\\') {
            // `\ No newline at end of file` — no line of its own.
            continue;
        }
        match raw.bytes().next() {
            Some(b' ') => {
                // Context: a line of both sides, a change on neither.
                old_line += 1;
                new_line += 1;
            }
            Some(b'-') => {
                if side == DiffSide::Original && (start..=end).contains(&old_line) {
                    return true;
                }
                old_line += 1;
            }
            Some(b'+') => {
                if side == DiffSide::Modified && (start..=end).contains(&new_line) {
                    return true;
                }
                new_line += 1;
            }
            _ => {}
        }
    }
    false
}
