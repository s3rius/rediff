//! The hover docs card: Ctrl/Cmd+hover over a symbol — on the diff's
//! new side, or inside a peek sheet, the page a go-to-definition
//! opened — asks the project's language servers for the symbol's docs,
//! and the root raises a card beside the mouse with them. The same
//! query asks whether the servers know a definition for the symbol: one
//! that does underlines on the gesture's home, the way a link reads —
//! the symbol is clickable. The pointer leaving the text, the modifier
//! letting go, or a newer word superseding the query all lower the card
//! and the underline — unless the pointer rests over the card or in
//! the reach between it and the word, which holds the card up while
//! the docs are read and scrolled ([`crate::app::hover_card_holds`]);
//! the word rules take over again once it leaves. The page keeps only
//! the query's stamp and the anchor — the card itself rides the root,
//! whose coordinate space the mouse's shares.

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
    /// - the pointer rests over the card or in the reach between it
    ///   and the word — nothing: the card stands while the docs are
    ///   read and scrolled, and the text under it is no gesture;
    /// - no text under the pointer, the old side of the diff, or the
    ///   modifier released — the card and the underline lower and any
    ///   query in flight stands down with them;
    /// - punctuation, no symbol — the same stand-down;
    /// - the word the standing query already asks for — nothing: its
    ///   answer is on its way, or the card and the underline stand
    ///   for it;
    /// - a new word — the stamp moves, the standing card lowers, the
    ///   query dispatches with the word's span held back as the
    ///   underline; the answer lands through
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
        // The card's keep-open reach holds the gesture: the pointer
        // traveling to the card or resting inside it reads the docs,
        // it does not gesture — whatever stands, the word rules wait.
        if crate::app::hover_card_holds(self.weak.as_ref(), window.mouse_position(), cx) {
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
        // The symbol under the pointer: the word the offset stands in.
        let Some((word, start)) = word_at(hit.text(), hit.offset()) else {
            self.hover_stand_down(cx);
            return;
        };
        let path = hit.position().path().to_string();
        let line = hit.position().line();
        // The standing word again: its answer is on its way, or the
        // card stands for it — neither re-dispatches.
        let standing = self.peek_hover.hover_query();
        if standing.is_some_and(|(q_path, q_line, q_word)| {
            q_path == &path && *q_line == line && q_word == &word
        }) {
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
        crate::app::clear_hover_card(self.weak.as_ref(), cx);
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
        crate::app::clear_hover_card(self.weak.as_ref(), cx);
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
            crate::app::show_hover_card(
                self.weak.as_ref(),
                docs,
                self.peek_hover.hover_anchor(),
                cx,
            );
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
    use std::{cell::RefCell, rc::Rc};

    use gpui_kit::{
        AppContext as _, Entity,
        base::NavStackState,
        component::diff::{DiffLinePosition, DiffMode, DiffSide},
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
}
