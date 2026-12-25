//! The peek & hover group: the peek sheets stacked on the window and
//! the hover gesture's standing state — the query's stamp and word, the
//! anchor, the held-back and standing underlines, and the sheet the
//! gesture stands in.
//!
//! The peek sheets are the review's own — the Ctrl/Cmd+click answers
//! the reviewer travels through, stacked top-last — and the hover
//! gesture rides them: its underline draws on the sheet the gesture
//! stood in, and a sheet closing lowers the gesture with it. The
//! dispatches themselves (the worker's jobs, the watches, the toasts)
//! stay the siblings' — [`super::peek`] and [`super::hover`] — this
//! group owns what they stand on.

use gpui_kit::{Entity, Pixels, Point, component::diff::DiffSpanHighlight};

use super::peek::PeekSheetView;

/// The peek & hover group's standing state: the stacked sheets and the
/// hover gesture's stands. Every access rides its interface — the
/// snapshots read, the operations write.
#[derive(Default)]
pub(super) struct PeekHover {
    /// The peek sheets stacked on the window, top sheet last — the
    /// Ctrl/Cmd+click answers the reviewer travels through. See
    /// [`peek`](super::peek).
    peek_sheets: Vec<Entity<PeekSheetView>>,
    /// Stamps the peek dispatches; an answer lands only on the sheet
    /// whose request it carries, and only while that sheet stands on
    /// top.
    peek_generation: u64,
    /// Stamps the hover dispatches; an answer lands only while its
    /// stamp stands — a newer hover supersedes the query that raised
    /// it. See [`hover`](super::hover).
    hover_generation: u64,
    /// The word the standing hover query asks for — file, one-based
    /// line, and the word itself — `None` while no query stands. The
    /// same word again neither re-dispatches nor re-stamps.
    hover_query: Option<(String, usize, String)>,
    /// The mouse's spot at the last hover event — the dispatch, or a
    /// move within the standing word — in the window's coordinates: the
    /// root's card lands beside it when the answer arrives.
    hover_anchor: Point<Pixels>,
    /// The span the standing hover query would underline — the word
    /// the pointer stands on, held back until the servers answer
    /// whether the symbol has a definition. See [`hover`](super::hover).
    hover_pending_underline: Option<DiffSpanHighlight>,
    /// The underline the diff draws for the hovered symbol — the
    /// standing gesture's proof that the symbol is clickable. See
    /// [`hover`](super::hover).
    hover_underline: Option<DiffSpanHighlight>,
    /// The peek sheet the standing hover gesture stands in — `None`
    /// while the gesture stands over the diff: the answer's underline
    /// routes to the home the query dispatched from. See
    /// [`hover`](super::hover).
    hover_sheet: Option<Entity<PeekSheetView>>,
}

impl PeekHover {
    // — The peek stack —

    /// The stacked sheets, top sheet last.
    pub(super) fn peek_sheets(&self) -> &[Entity<PeekSheetView>] {
        &self.peek_sheets
    }

    /// The top sheet, cloned — `None` while the stack stands empty.
    pub(super) fn peek_top(&self) -> Option<Entity<PeekSheetView>> {
        self.peek_sheets.last().cloned()
    }

    /// A sheet joins the stack — top-last.
    pub(super) fn push_peek_sheet(&mut self, view: Entity<PeekSheetView>) {
        self.peek_sheets.push(view);
    }

    /// The top sheet leaves the stack, cloned — the unwind's pop.
    pub(super) fn pop_peek_sheet(&mut self) -> Option<Entity<PeekSheetView>> {
        self.peek_sheets.pop()
    }

    /// The sheet at `ix` leaves the stack — a close or a same-file
    /// jump's removal.
    pub(super) fn remove_peek_sheet(&mut self, ix: usize) {
        self.peek_sheets.remove(ix);
    }

    /// The whole stack leaves with the page — the trip home.
    pub(super) fn clear_peek_sheets(&mut self) {
        self.peek_sheets.clear();
    }

    /// The peek dispatches' stamp. Test-only: production takes the
    /// stamp through [`bump_peek_generation`](Self::bump_peek_generation).
    #[cfg(test)]
    pub(super) const fn peek_generation(&self) -> u64 {
        self.peek_generation
    }

    /// A new peek dispatch takes the stamp: the next generation.
    pub(super) const fn bump_peek_generation(&mut self) -> u64 {
        self.peek_generation += 1;
        self.peek_generation
    }

    // — The hover gesture —

    /// The hover dispatches' stamp.
    pub(super) const fn hover_generation(&self) -> u64 {
        self.hover_generation
    }

    /// A new hover dispatch takes the stamp: the next generation.
    pub(super) const fn bump_hover_generation(&mut self) -> u64 {
        self.hover_generation += 1;
        self.hover_generation
    }

    /// The word the standing query asks for — `None` while no query
    /// stands.
    pub(super) const fn hover_query(&self) -> Option<&(String, usize, String)> {
        self.hover_query.as_ref()
    }

    /// The standing query stands (or forgets itself).
    pub(super) fn set_hover_query(&mut self, query: Option<(String, usize, String)>) {
        self.hover_query = query;
    }

    /// The mouse's spot the gesture last heard — the floor for where
    /// the card lands when the answer arrives. The raise reads the
    /// window's live mouse spot first (the pointer may have wandered
    /// within the hold since); this stored spot is what the card falls
    /// back to when the window cannot be read for it.
    pub(super) const fn hover_anchor(&self) -> Point<Pixels> {
        self.hover_anchor
    }

    /// The anchor stands at the mouse's spot now.
    pub(super) const fn set_hover_anchor(&mut self, anchor: Point<Pixels>) {
        self.hover_anchor = anchor;
    }

    /// The span the standing query would underline — held back until
    /// the servers answer. Test-only: production holds it through
    /// [`take_hover_pending_underline`](Self::take_hover_pending_underline).
    #[cfg(test)]
    pub(super) const fn hover_pending_underline(&self) -> Option<&DiffSpanHighlight> {
        self.hover_pending_underline.as_ref()
    }

    /// The pending span stands (or stands down).
    pub(super) fn set_hover_pending_underline(&mut self, underline: Option<DiffSpanHighlight>) {
        self.hover_pending_underline = underline;
    }

    /// The pending span leaves the gesture's hand — the answer's
    /// judgement decides whether it draws.
    pub(super) const fn take_hover_pending_underline(&mut self) -> Option<DiffSpanHighlight> {
        self.hover_pending_underline.take()
    }

    /// The underline the diff draws for the hovered symbol.
    pub(super) const fn hover_underline(&self) -> Option<&DiffSpanHighlight> {
        self.hover_underline.as_ref()
    }

    /// The standing underline lowers, handing back what it held.
    pub(super) const fn take_hover_underline(&mut self) -> Option<DiffSpanHighlight> {
        self.hover_underline.take()
    }

    /// The answer's underline stands — on the diff's home.
    pub(super) fn set_hover_underline(&mut self, underline: Option<DiffSpanHighlight>) {
        self.hover_underline = underline;
    }

    /// The gesture's sheet leaves with the stand-down, cloned.
    pub(super) const fn take_hover_sheet(&mut self) -> Option<Entity<PeekSheetView>> {
        self.hover_sheet.take()
    }

    /// The gesture's sheet stands (or stands down).
    pub(super) fn set_hover_sheet(&mut self, sheet: Option<Entity<PeekSheetView>>) {
        self.hover_sheet = sheet;
    }
}
