//! The diff viewer's find bar: a query over the installed diff's own
//! lines. Matches are scanned from the parsed files' source lines — the
//! diff component's own view of them, positions and text included — as
//! (position, span) pairs: the view paints each span as a highlight, and
//! the screen scrolls to the counted one with every next/prev step. The
//! chunk list's topbar search stays a different thing: it filters rows
//! by title, this searches the diff itself.

use std::ops::Range;

use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, Subscription, Window,
    component::{
        diff::{DiffLinePosition, DiffState},
        input::{InputEvent, InputState},
    },
};

use super::ReviewScreen;

/// The open find bar: its input, the standing query, and the matches
/// over the installed diff. Dropped with the bar — dropping the
/// subscription detaches the input's wiring.
pub(super) struct Find {
    pub(super) input: Entity<InputState>,
    /// The query as typed — the scanner folds case itself.
    pub(super) query: String,
    /// Every match in reading order: line first, then position within
    /// it.
    pub(super) matches: Vec<FindMatch>,
    /// The match the bar counts and the scroll stands on.
    pub(super) current: usize,
    /// Kept alive for the bar's lifetime.
    #[expect(dead_code)]
    pub(super) sub: Subscription,
}

/// One match: the line it sits on and the byte span within the line's
/// source text — the offsets the diff component maps onto its painted
/// (tab-expanded) form itself.
#[derive(Clone)]
pub(super) struct FindMatch {
    pub(super) position: DiffLinePosition,
    pub(super) span: Range<usize>,
}

impl ReviewScreen {
    /// Ctrl/Cmd+F: open the find bar over the diff — or put the cursor
    /// back in its input when the bar is already open.
    pub fn start_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(find) = self.diff_view.find() {
            let input = find.input.clone();
            input.read(cx).focus_handle(cx).focus(window, cx);
            return;
        }
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_placeholder("Find in diff…", window, cx);
            input
        });
        let sub = cx.subscribe(&input, |screen, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                screen.on_find_changed(&input, cx);
            }
        });
        self.diff_view.set_find(Some(Find {
            input: input.clone(),
            query: String::new(),
            matches: Vec::new(),
            current: 0,
            sub,
        }));
        input.read(cx).focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Close the bar and its highlights.
    pub(super) fn close_find(&mut self, cx: &mut Context<Self>) {
        self.diff_view.set_find(None);
        cx.notify();
    }

    /// ESC over the find bar: close it when its input holds the focus —
    /// the topbar search's ESC blurs itself first, so the two never
    /// compete. Returns whether the bar took the keystroke.
    pub fn escape_find(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        let Some(find) = self.diff_view.find() else {
            return false;
        };
        if !find.input.read(cx).focus_handle(cx).is_focused(window) {
            return false;
        }
        self.close_find(cx);
        true
    }

    /// A keystroke in the bar's input: rescan under the new query and
    /// stand on the first match — the count reads from there.
    pub(super) fn on_find_changed(&mut self, input: &Entity<InputState>, cx: &mut Context<Self>) {
        let query = input.read(cx).value().to_string();
        let matches = self.scan_matches(&query, cx);
        let Some(find) = self.diff_view.find_mut() else {
            return;
        };
        find.query = query;
        find.matches = matches;
        find.current = 0;
        if let Some(first) = find.matches.first().map(|m| m.position.clone()) {
            let diff_state = self.diff_view.diff_state();
            diff_state.update(cx, |state, cx| state.scroll_to_line(first, cx));
        }
        cx.notify();
    }

    /// Rescan under the standing query after the installed diff moved
    /// (a chunk switch, a reveal): the matches belong to the diff on
    /// screen now, and the count clamps onto them — without scrolling,
    /// the chunk switch already placed the view.
    pub(super) fn refresh_find(&mut self, cx: &mut Context<Self>) {
        let Some(query) = self.diff_view.find().map(|find| find.query.clone()) else {
            return;
        };
        let current = self.diff_view.find().map_or(0, |find| find.current);
        let matches = self.scan_matches(&query, cx);
        let Some(find) = self.diff_view.find_mut() else {
            return;
        };
        find.matches = matches;
        find.current = current.min(find.matches.len().saturating_sub(1));
        cx.notify();
    }

    /// The bar's next/prev step: walk the matches with wraparound and
    /// scroll the diff to the landed one.
    pub(super) fn find_next(&mut self, cx: &mut Context<Self>) {
        self.step_match(true, cx);
    }

    pub(super) fn find_prev(&mut self, cx: &mut Context<Self>) {
        self.step_match(false, cx);
    }

    fn step_match(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(find) = self.diff_view.find_mut() else {
            return;
        };
        if find.matches.is_empty() {
            return;
        }
        let len = find.matches.len();
        find.current = if forward {
            (find.current + 1) % len
        } else {
            (find.current + len - 1) % len
        };
        let position = find.matches[find.current].position.clone();
        let diff_state = self.diff_view.diff_state();
        diff_state.update(cx, |state, cx| state.scroll_to_line(position, cx));
        cx.notify();
    }

    /// The diff component's own change jumps (the review page's `n` and
    /// `p`): the next changed group below the viewport, backwards for
    /// the previous — across files, wherever the focus stands. An empty
    /// or still-loading diff simply has no groups to move to.
    pub fn jump_to_next_change(&mut self, cx: &mut Context<Self>) {
        let diff_state = self.diff_view.diff_state();
        diff_state.update(cx, DiffState::next_change);
    }

    pub fn jump_to_previous_change(&mut self, cx: &mut Context<Self>) {
        let diff_state = self.diff_view.diff_state();
        diff_state.update(cx, DiffState::previous_change);
    }

    /// Every case-insensitive occurrence of `query` in the installed
    /// diff's supplied lines — the patch's own lines, context included,
    /// each on its side. An empty query matches nothing: an open bar
    /// with nothing typed highlights nothing.
    fn scan_matches(&self, query: &str, cx: &App) -> Vec<FindMatch> {
        if query.is_empty() {
            return Vec::new();
        }
        let mut matches = Vec::new();
        for file in self.diff_view.diff_state().read(cx).files() {
            for (position, text) in file.source_lines() {
                for span in match_spans(text, query) {
                    matches.push(FindMatch {
                        position: position.clone(),
                        span,
                    });
                }
            }
        }
        matches
    }
}

/// All case-insensitive occurrences of `query` in `line`, as byte ranges
/// into the line's source text. Matching folds case per character and
/// never overlaps: a hit consumes its query's width, so `aaa` under
/// `aa` yields one span, not two.
fn match_spans(line: &str, query: &str) -> Vec<Range<usize>> {
    let query: Vec<char> = query.chars().collect();
    if query.is_empty() {
        return Vec::new();
    }
    let line: Vec<(usize, char)> = line.char_indices().collect();
    let mut spans = Vec::new();
    let mut ix = 0;
    while ix + query.len() <= line.len() {
        let hit = line[ix..ix + query.len()]
            .iter()
            .zip(&query)
            .all(|(lc, qc)| lc.1.to_lowercase().eq(qc.to_lowercase()));
        if hit {
            let (start, last) = (line[ix].0, line[ix + query.len() - 1]);
            spans.push(start..last.0 + last.1.len_utf8());
            ix += query.len();
        } else {
            ix += 1;
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scanner_folds_case_and_spans_every_hit() {
        // Case-insensitive, one hit.
        assert_eq!(match_spans("Hello World", "world"), vec![6..11]);
        // Several hits on one line, none overlapping.
        assert_eq!(match_spans("aa aa", "aa"), vec![0..2, 3..5]);
        // A hit consumes its query's width: `aaa` holds one `aa`.
        assert_eq!(match_spans("aaa", "aa"), vec![0..2]);
        // Nothing typed matches nothing; a miss matches nothing.
        assert!(match_spans("anything", "").is_empty(), "empty query");
        assert!(match_spans("anything", "zzz").is_empty(), "a miss");
        // A hit at the very ends.
        assert_eq!(match_spans("edge", "ed"), vec![0..2]);
        assert_eq!(match_spans("edge", "ge"), vec![2..4]);
    }

    #[test]
    fn the_scanner_keeps_byte_offsets_on_multibyte_lines() {
        // `Ä` is two bytes: the span's offsets stay byte-accurate around
        // it — the diff component maps them onto the painted line.
        assert_eq!(match_spans("Äpfel test", "test"), vec![7..11]);
        // The query itself multibyte, case-folded: `CAFÉ` hits `café`,
        // and the span ends past the accented byte pair.
        assert_eq!(match_spans("café time", "CAFÉ"), vec![0..5]);
    }
}
