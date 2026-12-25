//! The hover docs card: Ctrl/Cmd+hover over a symbol — on the diff's
//! new side, or inside a peek sheet, the page a go-to-definition
//! opened — asks the project's language servers for the symbol's docs,
//! and the root raises a card beside the mouse with them. The same
//! query asks whether the servers know a definition for the symbol: one
//! that does underlines on the gesture's home, the way a link reads —
//! the symbol is clickable. The pointer leaving the text, the modifier
//! letting go, or a newer word superseding the query all lower the card
//! and the underline — unless the pointer stays near the gesture with
//! no word under it — over the card, in the travel's gaps, or within
//! the hold around the symbol — which holds the card up while the docs
//! are read and scrolled ([`crate::hover_card::holds`]); a word under
//! the pointer is a gesture wherever it stands, so the card updates to
//! it as fast as the pointer moves, and the word rules take over again
//! once the pointer leaves the reach. The page keeps only the query's
//! stamp and the anchor — the card itself rides the root, whose
//! coordinate space the mouse's shares.

use std::path::PathBuf;

use futures::channel::oneshot;
use gpui_kit::{
    App, Context, Entity, Modifiers, WeakEntity, Window,
    component::diff::{DiffSide, DiffSpanHighlight, DiffTextPosition},
};

use crate::{entity, worker};

use super::{
    ReviewScreen,
    peek::{PeekSheetView, utf16_offset, word_at},
};

/// Where a hover gesture stands — the entry points name it. The screen
/// resolves the sheet: only the top one renders, so the top at dispatch
/// is the sheet that asked.
pub(super) enum HoverGesture {
    /// The review diff's text.
    Diff,
    /// A peek sheet's file pane — the page a go-to-definition opened.
    Sheet,
}

/// The Ctrl/Cmd+hover handler the diff's text and the peek sheets'
/// file panes carry: the pointer's spot decides the card's fate — see
/// [`ReviewScreen::hover_at`]. The window rides for the mouse's spot;
/// the answer lands through the watcher's own tick, never here.
pub(super) fn symbol_hover(
    weak: Option<&WeakEntity<ReviewScreen>>,
    hit: Option<&DiffTextPosition>,
    modifiers: Modifiers,
    window: &Window,
    cx: &mut App,
    gesture: HoverGesture,
) {
    entity::with_weak(weak, cx, move |screen, cx| {
        // The sheet gesture with no sheet standing — it closed under
        // the pointer: the gesture's home is gone. Stand down rather
        // than route the answer over the diff's coordinates.
        if matches!(gesture, HoverGesture::Sheet) && screen.peek_hover.peek_sheets().is_empty() {
            screen.hover_stand_down(cx);
            return;
        }
        let sheet = match gesture {
            HoverGesture::Diff => None,
            HoverGesture::Sheet => screen.peek_hover.peek_top(),
        };
        screen.hover_at(hit, modifiers, window, sheet, cx);
    });
}

impl ReviewScreen {
    /// One hover event, and what the pointer stands on decides:
    ///
    /// - the card's reach holds the pointer with no word under it —
    ///   over the card itself, in the travel's gaps, over the
    ///   whitespace and punctuation between words — nothing: the
    ///   card stands while the docs are read and scrolled, and the
    ///   anchor follows the pointer there, so an answer on its way
    ///   raises the card beside it;
    /// - no text under the pointer, the old side of the diff, or the
    ///   modifier released — the card and the underline lower and any
    ///   query in flight stands down with them;
    /// - punctuation, no symbol — the same stand-down;
    /// - the word the standing query already asks for — the query
    ///   neither re-dispatches nor re-stamps: the anchor follows the
    ///   pointer within the word, so an answer on its way lands beside
    ///   the pointer's latest spot, and the standing card and the
    ///   underline stand for the word;
    /// - a new word — the stamp moves, the standing card lowers, the
    ///   query dispatches with the word's span held back as the
    ///   underline, wherever the reach stands: a word under the
    ///   pointer is always a gesture; the answer lands through
    ///   [`on_hover_outcome`](Self::on_hover_outcome).
    ///
    /// `sheet` names the gesture's home: `None` over the diff, the
    /// peek sheet over a file pane. The underline draws on the home;
    /// every switch between homes goes through a stand-down — the
    /// sheet opening or closing lowers the standing query — so the
    /// dedup above never confuses the two.
    fn hover_at(
        &mut self,
        hit: Option<&DiffTextPosition>,
        modifiers: Modifiers,
        window: &Window,
        sheet: Option<Entity<PeekSheetView>>,
        cx: &mut Context<Self>,
    ) {
        // The symbol under the pointer: the word the offset stands in,
        // computed once — the reach's gate and the query's dispatch
        // both read it.
        let word = hit.and_then(|hit| word_at(hit.text(), hit.offset()));
        // The card's keep-open reach holds the gesture wherever no
        // word stands under the pointer: over the card itself, in the
        // travel's gaps, over the whitespace and punctuation between
        // words — the pointer travels or rests, it does not target. A
        // word under the pointer is a gesture wherever the reach
        // stands: the card updates to it instead of standing for the
        // word it left.
        if word.is_none()
            && crate::hover_card::holds(self.weak.as_ref(), window.mouse_position(), cx)
        {
            // The pointer reads or travels near the symbol: the anchor
            // follows it here as well, so an answer that lands after
            // the pointer has wandered off the word still raises the
            // card beside the pointer's latest spot — never far from
            // it, at raise time or after.
            self.peek_hover.set_hover_anchor(window.mouse_position());
            return;
        }
        // The gesture's reach: the new side — the diff's Modified side,
        // of which a sheet's whole-file patch is entirely made — with
        // the modifier held. Anything else — off the text, the old side
        // the servers cannot see, or the modifier let go — stands the
        // card down.
        let reached = hit.is_some_and(|hit| {
            hit.position().side() != DiffSide::Original && (modifiers.control || modifiers.platform)
        });
        let Some(hit) = hit.filter(|_| reached) else {
            self.hover_stand_down(cx);
            return;
        };
        // No word under the pointer outside the reach — punctuation,
        // indentation — stands the card down.
        let Some((word, start)) = word else {
            self.hover_stand_down(cx);
            return;
        };
        let path = hit.position().path().to_string();
        let line = hit.position().line();
        // The standing word again: its answer is on its way, or the
        // card stands for it — neither re-dispatches. The anchor
        // follows the pointer within the word, so an answer on its way
        // lands beside the pointer's latest spot, not the one the
        // gesture entered at.
        let standing = self.peek_hover.hover_query();
        if standing.is_some_and(|(q_path, q_line, q_word)| {
            q_path == &path && *q_line == line && q_word == &word
        }) {
            self.peek_hover.set_hover_anchor(window.mouse_position());
            return;
        }
        // A new word: the stamp moves, the standing card lowers, the
        // query dispatches. The anchor is the mouse's spot now — the
        // card lands beside it when the answer arrives. The word's own
        // span stands by as the underline: it draws once the servers
        // answer that the symbol has a definition.
        let id = self.peek_hover.bump_hover_generation();
        // The span counts the line's bytes — the unit the diff's spans
        // share — and rides transparent: the underline alone carries
        // the emphasis, the way a link reads.
        let underline = DiffSpanHighlight::new(hit.position().clone(), start..start + word.len())
            .with_background(gpui_kit::transparent_black())
            .with_underline();
        self.peek_hover
            .set_hover_query(Some((path.clone(), line, word)));
        self.peek_hover.set_hover_anchor(window.mouse_position());
        // The standing underline lowers — the gesture moved to a new
        // word — before the new home takes the query's name.
        self.lower_hover_underline(cx);
        self.peek_hover.set_hover_sheet(sheet);
        self.peek_hover.set_hover_pending_underline(Some(underline));
        crate::hover_card::clear(self.weak.as_ref(), cx);
        let (tx, rx) = oneshot::channel();
        if !self.worker.send(worker::Job::Hover {
            target: self.target.clone(),
            file: PathBuf::from(path),
            // The diff's line is one-based; the LSP counts from zero.
            // A file too long to count in u32 lines stands outside the
            // query's reach — the clamp keeps it there.
            line: u32::try_from(line.saturating_sub(1)).unwrap_or(u32::MAX),
            character: u32::try_from(utf16_offset(hit.text(), start)).unwrap_or(u32::MAX),
            reply: tx,
        }) {
            // The worker is gone: no docs will come; the card stays
            // down and nothing underlines. Hover is a transient
            // gesture — no toast over it.
            self.peek_hover.set_hover_query(None);
            self.peek_hover.set_hover_pending_underline(None);
            return;
        }
        spawn_hover_watch(id, rx, cx);
    }

    /// The card's stand-down: the query in flight stands down — its
    /// answer will find a newer stamp and drop — the word forgets
    /// itself, the standing underline lowers with the card, and the
    /// root lowers its card. Crate-visible: the card's layer lowers it
    /// when the pointer leaves the card's reach.
    pub(crate) fn hover_stand_down(&mut self, cx: &mut Context<Self>) {
        self.peek_hover.bump_hover_generation();
        self.peek_hover.set_hover_query(None);
        self.peek_hover.set_hover_pending_underline(None);
        self.lower_hover_underline(cx);
        crate::hover_card::clear(self.weak.as_ref(), cx);
    }

    /// Lower the standing underline — the diff's, or the peek sheet's
    /// the gesture stood in — and forget which sheet held it. The
    /// notify rides a change only: this fires on every stand-down the
    /// gesture does not reach — punctuation, the modifier let go — and
    /// those redraw nothing.
    fn lower_hover_underline(&mut self, cx: &mut Context<Self>) {
        if self.peek_hover.take_hover_underline().is_some() {
            cx.notify();
        }
        if let Some(sheet) = self.peek_hover.take_hover_sheet() {
            sheet.update(cx, |sheet, cx| sheet.set_file_underline(None, cx));
        }
    }

    /// A hover query's answer: the card rises with the docs while the
    /// stamp stands and the servers said something, and a symbol the
    /// servers hold a definition for underlines on the gesture's home
    /// — the clickable proof. A failure or a lost reply leaves both
    /// down — hover is a transient gesture, and a toast over it would
    /// be noise.
    pub(super) fn on_hover_outcome(
        &mut self,
        id: u64,
        outcome: Option<worker::Outcome>,
        cx: &mut Context<Self>,
    ) {
        if self.peek_hover.hover_generation() != id {
            return;
        }
        let probe = match outcome {
            Some(worker::Outcome::Hover(Ok(probe))) => Some(probe),
            _ => None,
        };
        // The underline: the span the query stood for draws as a link
        // once the servers say the symbol has a definition — on the
        // home the gesture stands in, the diff or the sheet.
        let defined = probe.as_ref().is_some_and(|probe| probe.defined);
        let underline = self
            .peek_hover
            .take_hover_pending_underline()
            .filter(|_| defined);
        match self.peek_hover.take_hover_sheet() {
            None => {
                let drew = self.peek_hover.hover_underline().is_some() || underline.is_some();
                self.peek_hover.set_hover_underline(underline);
                if drew {
                    cx.notify();
                }
            }
            Some(sheet) => {
                sheet.update(cx, |sheet, cx| sheet.set_file_underline(underline, cx));
            }
        }
        // An empty answer carries no docs to show.
        let docs = probe
            .and_then(|probe| probe.docs)
            .filter(|docs| !docs.text.trim().is_empty());
        if let Some(docs) = docs {
            // The card rises beside the pointer where it stands now,
            // not where the last hover event heard it: the diff reports
            // a hover only when the word under the pointer changes, so
            // the stored anchor trails the pointer by up to a character
            // — enough to read as off from where the gesture points.
            // The window's live mouse position is the pointer's true
            // spot at the raise; the stored anchor is the floor for the
            // rare raise that cannot read the window (closed, or already
            // on the update stack).
            let anchor = self
                .window_handle
                .update(cx, |_view, window, _cx| window.mouse_position())
                .unwrap_or_else(|_| self.peek_hover.hover_anchor());
            crate::hover_card::show(self.weak.as_ref(), docs, anchor, cx);
        }
    }
}

/// Watch a query's answer: the docs land on the card while the stamp
/// still stands. The window is never touched here — the card rides the
/// root, and the root raises it through its own state.
fn spawn_hover_watch(id: u64, rx: oneshot::Receiver<worker::Outcome>, cx: &Context<ReviewScreen>) {
    cx.spawn(async move |this: WeakEntity<ReviewScreen>, cx| {
        let outcome = rx.await.ok();
        if let Some(screen) = this.upgrade() {
            screen.update(cx, |screen, cx| {
                screen.on_hover_outcome(id, outcome, cx);
            });
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::HashMap, rc::Rc};

    use gpui_kit::{
        AppContext as _, Bounds, Entity, IntoElement, ParentElement as _, Pixels, Point, Render,
        Styled as _,
        base::NavStackState,
        component::diff::{Diff, DiffFile, DiffLinePosition, DiffMode, DiffSide, DiffState},
        div, point, px, size,
    };
    use rediff_core::HoverDocs;

    use crate::worker::{self, ReviewTarget};

    use super::*;

    /// A review screen on a real window root — the state tests ride,
    /// shaped like the peek tests' harness.
    fn screen_on(
        cx: &mut gpui_kit::TestAppContext,
    ) -> (Entity<ReviewScreen>, &mut gpui_kit::VisualTestContext) {
        cx.update(gpui_kit::init);
        let worker = worker::spawn();
        let stack = cx.new(|_| NavStackState::new());
        let slot: Rc<RefCell<Option<Entity<ReviewScreen>>>> = Rc::new(RefCell::new(None));
        let (_, cx) = cx.add_window_view({
            let slot = slot.clone();
            move |window, cx| {
                let screen = cx.new(|cx| {
                    ReviewScreen::new(
                        None,
                        stack,
                        window.window_handle(),
                        worker.clone(),
                        None,
                        PathBuf::from("."),
                        ReviewTarget::WorkingTree,
                        DiffMode::Unified,
                        crate::comments::Reviewer::default(),
                        cx,
                    )
                });
                let weak = screen.downgrade();
                screen.update(cx, |screen, _| screen.set_weak_self(weak));
                *slot.borrow_mut() = Some(screen.clone());
                gpui_kit::base::Root::new(screen, window, cx)
            }
        });
        let screen = slot.borrow().clone().expect("the screen was built");
        (screen, cx)
    }

    /// The span a dispatch holds back: the word's bytes on its line,
    /// link-styled — transparent fill, underline carrying the emphasis.
    fn pending_underline() -> DiffSpanHighlight {
        DiffSpanHighlight::new(DiffLinePosition::new("a.rs", DiffSide::Modified, 3), 4..9)
            .with_background(gpui_kit::transparent_black())
            .with_underline()
    }

    /// A hover answer carrying a definition: the span the dispatch held
    /// back draws on the diff — the clickable symbol, underlined.
    #[gpui_kit::test]
    fn a_defined_symbol_underlines_the_hovered_word(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = screen_on(cx);
        cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                screen.peek_hover.bump_hover_generation();
                screen
                    .peek_hover
                    .set_hover_pending_underline(Some(pending_underline()));
                screen.on_hover_outcome(
                    1,
                    Some(worker::Outcome::Hover(Ok(worker::HoverOutcome {
                        docs: None,
                        defined: true,
                    }))),
                    cx,
                );
                assert!(
                    screen.peek_hover.hover_underline().is_some(),
                    "the definition's answer underlines the word"
                );
            });
        });
    }

    /// No definition: nothing underlines — the docs ride the card on
    /// their own, and the word stands plain.
    #[gpui_kit::test]
    fn an_undefined_symbol_leaves_the_word_plain(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = screen_on(cx);
        cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                screen.peek_hover.bump_hover_generation();
                screen
                    .peek_hover
                    .set_hover_pending_underline(Some(pending_underline()));
                screen.on_hover_outcome(
                    1,
                    Some(worker::Outcome::Hover(Ok(worker::HoverOutcome {
                        docs: Some(HoverDocs {
                            markdown: false,
                            text: "docs".to_owned(),
                        }),
                        defined: false,
                    }))),
                    cx,
                );
                assert!(
                    screen.peek_hover.hover_underline().is_none(),
                    "no definition, no underline — docs alone do not draw one"
                );
            });
        });
    }

    /// The stand-down: the gesture's end lowers the standing underline
    /// and forgets the held-back span with it.
    #[gpui_kit::test]
    fn the_stand_down_lowers_the_underline(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = screen_on(cx);
        cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                screen
                    .peek_hover
                    .set_hover_pending_underline(Some(pending_underline()));
                screen
                    .peek_hover
                    .set_hover_underline(Some(pending_underline()));
                screen.hover_stand_down(cx);
                assert!(
                    screen.peek_hover.hover_underline().is_none(),
                    "the underline lowers"
                );
                assert!(
                    screen.peek_hover.hover_pending_underline().is_none(),
                    "the held-back span goes with it"
                );
            });
        });
    }

    /// A newer stamp supersedes: a late answer of an older query finds
    /// the stamp moved and drops — no underline draws.
    #[gpui_kit::test]
    fn a_superseded_answer_drops(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = screen_on(cx);
        cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                // Two dispatches stand: the stamp moved past the answer's.
                screen.peek_hover.bump_hover_generation();
                screen.peek_hover.bump_hover_generation();
                screen
                    .peek_hover
                    .set_hover_pending_underline(Some(pending_underline()));
                screen.on_hover_outcome(
                    1, // the stamp the dispatch left behind
                    Some(worker::Outcome::Hover(Ok(worker::HoverOutcome {
                        docs: None,
                        defined: true,
                    }))),
                    cx,
                );
                assert!(
                    screen.peek_hover.hover_underline().is_none(),
                    "a superseded answer draws nothing"
                );
            });
        });
    }

    /// The pointer resting over the card holds the gesture: the diff's
    /// hover watcher asks the card's reach before it stands anything
    /// down — a stand-down under the card is no gesture at all, the
    /// pointer there is reading. Away from the reach, the word rules
    /// take over again: off the text, the gesture stands down.
    #[gpui_kit::test]
    fn the_pointer_over_the_card_holds_the_gesture(cx: &mut gpui_kit::TestAppContext) {
        type Built = (Entity<crate::app::RediffApp>, Entity<ReviewScreen>);
        cx.update(gpui_kit::init);
        let worker = worker::spawn();
        let stack = cx.new(|_| NavStackState::new());
        let slot: Rc<RefCell<Option<Built>>> = Rc::new(RefCell::new(None));
        let (_, cx) = cx.add_window_view({
            let slot = slot.clone();
            move |window, cx| {
                let app = cx.new(|cx| crate::app::RediffApp::new(None, window, cx));
                let app_weak = app.downgrade();
                let screen = cx.new(|cx| {
                    ReviewScreen::new(
                        Some(app_weak),
                        stack.clone(),
                        window.window_handle(),
                        worker.clone(),
                        None,
                        PathBuf::from("."),
                        ReviewTarget::WorkingTree,
                        DiffMode::Unified,
                        crate::comments::Reviewer::default(),
                        cx,
                    )
                });
                *slot.borrow_mut() = Some((app, screen.clone()));
                gpui_kit::base::Root::new(screen, window, cx)
            }
        });
        let (app, screen) = slot
            .borrow()
            .clone()
            .expect("the app and screen were built");
        // The card's reach stands over the window's top-left corner.
        cx.update(|_window, cx| {
            app.update(cx, |app, _| {
                app.hover_card_region = Some(gpui_kit::Bounds::new(
                    gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(0.)),
                    gpui_kit::size(gpui_kit::px(400.), gpui_kit::px(400.)),
                ));
            });
        });
        // The pointer rests inside the reach: a gesture that would
        // stand down finds the card holding — nothing moves.
        cx.simulate_mouse_move(
            gpui_kit::point(gpui_kit::px(50.), gpui_kit::px(50.)),
            None,
            Modifiers::default(),
        );
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| {
                screen.peek_hover.bump_hover_generation();
                screen.hover_at(None, Modifiers::default(), window, None, cx);
                assert_eq!(
                    screen.peek_hover.hover_generation(),
                    1,
                    "the stand-down under the card is held"
                );
            });
        });
        // Away from the reach, the word rules take over: off the text,
        // the stand-down stands.
        cx.simulate_mouse_move(
            gpui_kit::point(gpui_kit::px(900.), gpui_kit::px(900.)),
            None,
            Modifiers::default(),
        );
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| {
                screen.hover_at(None, Modifiers::default(), window, None, cx);
                assert_eq!(
                    screen.peek_hover.hover_generation(),
                    2,
                    "off the reach, the stand-down stands"
                );
            });
        });
    }

    /// The window's root for the reach test: a real diff carrying the
    /// hover handler, so the pointer's spots are the diff's own and the
    /// gesture rides the real wiring. The probe records every word the
    /// pointer finds — and the first gap without one — before the
    /// gesture runs.
    struct ReachProbe {
        diff: Entity<DiffState>,
        weak_hover: Option<WeakEntity<ReviewScreen>>,
        spots: Rc<RefCell<HashMap<String, Point<Pixels>>>>,
    }

    impl Render for ReachProbe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let weak_hover = self.weak_hover.clone();
            let spots = self.spots.clone();
            div()
                .size_full()
                .child(Diff::new(&self.diff).w_full().h_full().on_text_hover(
                    move |hit, modifiers, window, cx| {
                        // The probe records every word the pointer
                        // finds, and the first spot without one — the
                        // travel's whitespace.
                        if let Some(hit) = hit {
                            let spot = window.mouse_position();
                            match word_at(hit.text(), hit.offset()) {
                                Some((word, _)) => {
                                    spots.borrow_mut().entry(word).or_insert_with(|| spot);
                                }
                                None => {
                                    spots
                                        .borrow_mut()
                                        .entry(String::new())
                                        .or_insert_with(|| spot);
                                }
                            }
                        }
                        symbol_hover(
                            weak_hover.as_ref(),
                            hit,
                            modifiers,
                            window,
                            cx,
                            HoverGesture::Diff,
                        );
                    },
                ))
        }
    }

    /// What the reach harness stands: the app, the screen, the probe's
    /// word spots, and the window's test context.
    type Reach<'a> = (
        Entity<crate::app::RediffApp>,
        Entity<ReviewScreen>,
        Rc<RefCell<HashMap<String, Point<Pixels>>>>,
        &'a mut gpui_kit::VisualTestContext,
    );

    /// A review screen over a real diff carrying the hover handler —
    /// the reach test's harness: the window's root is the diff itself,
    /// so the pointer's spots are the diff's own. The worker is a real
    /// thread: every word the probe finds dispatches a hover, and its
    /// answer's wake rides that thread — parking stands allowed for
    /// the sanctioned mix of deterministic scheduling and real I/O.
    fn reach_over(cx: &mut gpui_kit::TestAppContext) -> Reach<'_> {
        type Built = (Entity<crate::app::RediffApp>, Entity<ReviewScreen>);
        cx.update(gpui_kit::init);
        cx.dispatcher.allow_parking();
        let worker = worker::spawn();
        let stack = cx.new(|_| NavStackState::new());
        let slot: Rc<RefCell<Option<Built>>> = Rc::new(RefCell::new(None));
        // Where the probe found each word and the gap, as pointer spots.
        let spots: Rc<RefCell<HashMap<String, Point<Pixels>>>> =
            Rc::new(RefCell::new(HashMap::new()));
        let files = DiffFile::parse(
            "\
--- a/words.py
+++ b/words.py
@@ -0,0 +1,2 @@
+def alpha(): pass
+def beta(): pass
",
        )
        .expect("the patch parses");
        let (_, cx) = cx.add_window_view({
            let (slot, spots) = (slot.clone(), spots.clone());
            move |window, cx| {
                let app = cx.new(|cx| crate::app::RediffApp::new(None, window, cx));
                let app_weak = app.downgrade();
                let screen = cx.new(|cx| {
                    ReviewScreen::new(
                        Some(app_weak),
                        stack,
                        window.window_handle(),
                        worker,
                        None,
                        PathBuf::from("."),
                        ReviewTarget::WorkingTree,
                        DiffMode::Unified,
                        crate::comments::Reviewer::default(),
                        cx,
                    )
                });
                *slot.borrow_mut() = Some((app, screen.clone()));
                let diff = cx.new(|cx| DiffState::new(files, cx).with_mode(DiffMode::Unified));
                ReachProbe {
                    diff,
                    weak_hover: Some(screen.downgrade()),
                    spots,
                }
            }
        });
        let (app, screen) = slot
            .borrow()
            .clone()
            .expect("the app and screen were built");
        (app, screen, spots, cx)
    }

    /// The hold around the word keeps the card while the pointer
    /// wanders near the symbol it was raised for: leaving the word in
    /// any direction stands the card up within the hold, and a trip
    /// beyond it lowers the card. The region stands by hand here —
    /// the same shape the root's render rides (hold 64, reach 16) —
    /// the test window's root being the probe, not the app; the real
    /// region's shape is pinned in the app's reach test.
    #[gpui_kit::test]
    fn the_hold_around_the_word_keeps_the_card_near_the_symbol(cx: &mut gpui_kit::TestAppContext) {
        let (app, screen, spots, cx) = reach_over(cx);
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
        let ctrl = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        'seek: for row in 0..40u8 {
            for col in 0..80u8 {
                cx.simulate_mouse_move(
                    point(px(f32::from(col) * 3.), px(f32::from(row) * 2.)),
                    None,
                    ctrl,
                );
                if spots.borrow().contains_key("alpha") {
                    break 'seek;
                }
            }
        }
        let alpha_spot = {
            let spots = spots.borrow();
            *spots.get("alpha").expect("the probe found alpha")
        };
        // Gesture onto alpha: the query dispatches, and the card rises
        // at the anchor as if the answer had carried docs. A move off
        // the word first resets what the diff heard — the probe ended
        // on the word itself, and the same spot again says nothing.
        cx.simulate_mouse_move(point(px(0.), px(0.)), None, ctrl);
        cx.simulate_mouse_move(alpha_spot, None, ctrl);
        let anchor = screen.update(cx, |screen, _| screen.peek_hover.hover_anchor());
        let app_weak = app.downgrade();
        let origin = point(anchor.x + px(16.), anchor.y + px(16.));
        let card_bounds = Bounds::new(origin, size(px(54.), px(46.)));
        let word_hold = Bounds::new(
            point(anchor.x - px(64.), anchor.y - px(64.)),
            size(px(128.), px(128.)),
        );
        let union = word_hold.union(&card_bounds);
        let region = Bounds::new(
            point(union.origin.x - px(16.), union.origin.y - px(16.)),
            size(union.size.width + px(32.), union.size.height + px(32.)),
        );
        cx.update(|_window, cx| {
            crate::hover_card::show(
                Some(&app_weak),
                HoverDocs {
                    markdown: false,
                    text: "docs".to_owned(),
                },
                anchor,
                cx,
            );
            app.update(cx, |app, _| {
                app.hover_card_region = Some(region);
            });
        });
        let stands = cx.update(|_window, cx| app.read(cx).hover_card.is_some());
        assert!(stands, "the card rises at the word");
        // Up from the word, inside the hold: the card stands — the
        // pointer wandered near the symbol, it did not leave it.
        cx.simulate_mouse_move(point(alpha_spot.x, alpha_spot.y - px(40.)), None, ctrl);
        let stands = cx.update(|_window, cx| app.read(cx).hover_card.is_some());
        assert!(
            stands,
            "the pointer within the hold keeps the card near the symbol"
        );
        // Back onto the word, so the move beyond it is a change the
        // diff reports — the card's layer is not drawn in this
        // harness, and the watcher is the only ear here.
        cx.simulate_mouse_move(alpha_spot, None, ctrl);
        // Farther left, beyond the hold and the card's reach: the
        // card lowers — the pointer has left the gesture's country.
        cx.simulate_mouse_move(point(alpha_spot.x - px(100.), alpha_spot.y), None, ctrl);
        let stands = cx.update(|_window, cx| app.read(cx).hover_card.is_some());
        assert!(!stands, "a trip beyond the hold lowers the card");
    }

    /// The anchor follows the pointer through the hold, not just the
    /// word: an answer that lands after the pointer has wandered off
    /// the symbol still raises the card beside the pointer's latest
    /// spot — the card never raises far from the pointer.
    #[gpui_kit::test]
    fn the_anchor_follows_the_pointer_through_the_hold(cx: &mut gpui_kit::TestAppContext) {
        let (app, screen, spots, cx) = reach_over(cx);
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
        let ctrl = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        'seek: for row in 0..40u8 {
            for col in 0..80u8 {
                cx.simulate_mouse_move(
                    point(px(f32::from(col) * 3.), px(f32::from(row) * 2.)),
                    None,
                    ctrl,
                );
                if spots.borrow().contains_key("alpha") && spots.borrow().contains_key("") {
                    break 'seek;
                }
            }
        }
        let (alpha_spot, gap_spot) = {
            let spots = spots.borrow();
            (
                *spots.get("alpha").expect("the probe found alpha"),
                *spots.get("").expect("the probe found a gap"),
            )
        };
        // Gesture onto alpha: the query dispatches and the anchor
        // stands at the word. A move off the word first resets what
        // the diff heard — the probe ended on it, and the same spot
        // again says nothing.
        cx.simulate_mouse_move(point(px(0.), px(0.)), None, ctrl);
        cx.simulate_mouse_move(alpha_spot, None, ctrl);
        let anchor = screen.update(cx, |screen, _| screen.peek_hover.hover_anchor());
        assert_eq!(anchor, alpha_spot, "the anchor stands at the word");
        // The hold region stands around the word, as a raised card's
        // reach would.
        let region = Bounds::new(
            point(alpha_spot.x - px(80.), alpha_spot.y - px(80.)),
            size(px(160.), px(160.)),
        );
        cx.update(|_window, cx| {
            app.update(cx, |app, _| {
                app.hover_card_region = Some(region);
            });
        });
        // The pointer wanders off the word into the hold — the gap's
        // whitespace — before any answer lands: the gesture is held
        // and the anchor follows it there.
        cx.simulate_mouse_move(gap_spot, None, ctrl);
        let (anchor, query) = screen.update(cx, |screen, _| {
            (
                screen.peek_hover.hover_anchor(),
                screen.peek_hover.hover_query().cloned(),
            )
        });
        assert_eq!(
            anchor, gap_spot,
            "the anchor follows the pointer through the hold"
        );
        assert_eq!(
            query.map(|(_, _, word)| word),
            Some("alpha".to_owned()),
            "the held gesture neither re-dispatches nor re-stamps"
        );
    }

    /// The card rises at the pointer's spot where it stands when the
    /// answer lands, not the spot the last hover event stored: the diff
    /// reports a hover only when the word under the pointer changes, so
    /// the stored anchor trails the pointer by up to a character. The
    /// raise reads the window's live mouse position — as the async watch
    /// does in the running app, where the window is free — and stands
    /// the card beside the pointer, not behind it.
    #[gpui_kit::test]
    fn the_raise_reads_the_pointer_not_the_stored_anchor(cx: &mut gpui_kit::TestAppContext) {
        let (app, screen, _spots, cx) = reach_over(cx);
        // The pointer rests at one spot; the stored anchor trails it.
        let live = point(px(300.), px(300.));
        let stored = point(px(100.), px(100.));
        cx.simulate_mouse_move(live, None, Modifiers::default());
        // Stand the trailing anchor and take the stamp the answer must
        // carry.
        let id = cx.update(|_window, cx| {
            screen.update(cx, |screen, _| {
                screen.peek_hover.set_hover_anchor(stored);
                screen.peek_hover.bump_hover_generation()
            })
        });
        // The answer lands with docs. The raise rides the entity alone —
        // no window on the update stack — so it reads the window's live
        // mouse spot, the way the watch does in the running app.
        cx.update_entity(&screen, |screen, cx| {
            screen.on_hover_outcome(
                id,
                Some(worker::Outcome::Hover(Ok(worker::HoverOutcome {
                    docs: Some(HoverDocs {
                        markdown: false,
                        text: "docs".to_owned(),
                    }),
                    defined: false,
                }))),
                cx,
            );
        });
        let anchor =
            cx.update(|_window, cx| app.read(cx).hover_card.as_ref().map(|card| card.anchor));
        assert_eq!(
            anchor,
            Some(live),
            "the card rises at the pointer's live spot, not the stored anchor"
        );
    }

    #[gpui_kit::test]
    fn a_word_under_the_pointer_gestures_through_the_reach(cx: &mut gpui_kit::TestAppContext) {
        let (app, screen, spots, cx) = reach_over(cx);
        // Draw the diff so its runs stand, then probe for the spots:
        // moves across the diff's opening lines record every word the
        // pointer stands on — and the first gap without one — until
        // the hunt targets are found.
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
        let ctrl = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        'seek: for row in 0..80u8 {
            for col in 0..80u8 {
                cx.simulate_mouse_move(
                    point(px(f32::from(col) * 3.), px(f32::from(row) * 2.)),
                    None,
                    ctrl,
                );
                let spots = spots.borrow();
                if spots.contains_key("alpha")
                    && spots.contains_key("beta")
                    && spots.contains_key("")
                {
                    break 'seek;
                }
            }
        }
        let (alpha_spot, beta_spot, gap_spot) = {
            let spots = spots.borrow();
            (
                *spots.get("alpha").expect("the probe found alpha"),
                *spots.get("beta").expect("the probe found beta"),
                *spots.get("").expect("the probe found a gap"),
            )
        };
        // Stand the card's reach over all three spots, as a raised
        // card whose travel spans them would.
        let min_x = alpha_spot.x.min(beta_spot.x).min(gap_spot.x);
        let min_y = alpha_spot.y.min(beta_spot.y).min(gap_spot.y);
        let max_x = alpha_spot.x.max(beta_spot.x).max(gap_spot.x);
        let max_y = alpha_spot.y.max(beta_spot.y).max(gap_spot.y);
        let region = Bounds::new(
            point(min_x - px(16.), min_y - px(16.)),
            size(max_x - min_x + px(32.), max_y - min_y + px(32.)),
        );
        cx.update(|_window, cx| {
            app.update(cx, |app, _| {
                app.hover_card_region = Some(region);
            });
        });
        // A move off the words resets what the pointer last heard, so
        // each gesture below is a change the diff reports.
        cx.simulate_mouse_move(point(px(0.), px(0.)), None, ctrl);
        // The first word gestures: the query stands for it.
        cx.simulate_mouse_move(alpha_spot, None, ctrl);
        let query = screen.update(cx, |screen, _| screen.peek_hover.hover_query().cloned());
        assert_eq!(
            query.as_ref().map(|(_, _, word)| word.as_str()),
            Some("alpha"),
            "the word under the pointer becomes the standing query"
        );
        // The pointer moving within the word keeps the query — and the
        // anchor follows it, so the answer lands beside the pointer's
        // latest spot rather than the spot the gesture entered at.
        let moved = point(alpha_spot.x + px(12.), alpha_spot.y);
        let generation = screen.update(cx, |screen, _| screen.peek_hover.hover_generation());
        cx.simulate_mouse_move(moved, None, ctrl);
        let (query, anchor, moved_generation) = screen.update(cx, |screen, _| {
            (
                screen.peek_hover.hover_query().cloned(),
                screen.peek_hover.hover_anchor(),
                screen.peek_hover.hover_generation(),
            )
        });
        assert_eq!(
            query.as_ref().map(|(_, _, word)| word.as_str()),
            Some("alpha"),
            "the same word neither re-dispatches nor re-stamps"
        );
        assert_eq!(
            moved_generation, generation,
            "the same word leaves the stamp standing"
        );
        assert_eq!(
            anchor, moved,
            "the anchor follows the pointer within the standing word"
        );
        // The travel holds: the pointer crossing the gap between the
        // words — inside the reach, no word under it — keeps the
        // standing query, the way a pointer traveling to the card
        // must.
        cx.simulate_mouse_move(gap_spot, None, ctrl);
        let query = screen.update(cx, |screen, _| screen.peek_hover.hover_query().cloned());
        assert_eq!(
            query.as_ref().map(|(_, _, word)| word.as_str()),
            Some("alpha"),
            "the travel's gap holds the standing query"
        );
        // The second word — inside the same reach — gestures through
        // it: the query updates instead of leaving the first behind.
        cx.simulate_mouse_move(beta_spot, None, ctrl);
        let query = screen.update(cx, |screen, _| screen.peek_hover.hover_query().cloned());
        assert_eq!(
            query.as_ref().map(|(_, _, word)| word.as_str()),
            Some("beta"),
            "a word under the pointer gestures through the card's reach"
        );
    }
}
