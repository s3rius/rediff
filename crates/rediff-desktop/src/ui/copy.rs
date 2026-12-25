//! The copy control: the ghost icon button that writes a string to the
//! clipboard at one click, and the "Copied!" word that answers it.
//! gpui's labels are no more selectable than this is willing to be, so
//! the button is how the reviewer carries a verification code, a
//! comment's text, or a code block to their paste.
//!
//! The answer floats beside the button, not as the tooltip: a press
//! dismisses the hover tooltip until the pointer leaves the trigger, so
//! the click's feedback cannot be the tooltip itself — the word stands
//! in the tooltip's own styling for the moment it takes to read, the
//! file header's copy control's own bubble. It rides out of the flow,
//! clear of the button's edge: the word never moves the icon. The word
//! fades in on the click and fades out at the end of its moment — the
//! motion presence's own enter and exit, so nothing pops. Every click
//! stands it anew: a newer click takes the stand over, and the older
//! click's timer stands the word down only while no newer click has.

use std::time::Duration;

use gpui_kit::{
    App, ClipboardItem, ElementId, IntoElement, RenderOnce, Window,
    base::motion::{Presence, Transition},
    component::{
        ActiveTheme as _, IconName, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
};

/// How long the "Copied!" word stands beside the button after a click:
/// long enough to read, short enough to be a blink.
const COPIED_DURATION: Duration = Duration::from_millis(500);

/// How long the word's fade rides in and out: the tooltip's own enter
/// timing — quick enough to stay a blink beside the moment.
const FADE_DURATION: Duration = Duration::from_millis(150);

/// The copy control's state, kept per button by the window across the
/// frames while the button stands: whether the word stands, and the
/// count of clicks — every click takes the stand over with its own
/// timer, and a timer stands the word down only while no newer click
/// has taken the stand over first.
#[derive(Default)]
struct CopyState {
    copied: bool,
    clicks: u32,
}

/// The copy button: `text` onto the clipboard at one click, the
/// tooltip spelling what rides. Every click stands the "Copied!" word
/// beside the button for [`COPIED_DURATION`] — the click's receipt,
/// standing anew on every click. The accessibility label stands with
/// the tooltip — the button's name is its trade.
pub fn copy_button(
    id: impl Into<ElementId>,
    text: String,
    tooltip: &'static str,
) -> impl IntoElement {
    CopyButton {
        id: id.into(),
        text,
        tooltip,
    }
}

#[derive(IntoElement)]
struct CopyButton {
    id: ElementId,
    text: String,
    tooltip: &'static str,
}

impl RenderOnce for CopyButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        // The state stands per button: the window keeps it across the
        // frames while the button stands, and drops it when the button
        // leaves the tree. The id's own string names the selectors.
        let id_text = self.id.to_string();
        let copied_selector = format!("{id_text}-copied");
        let state = window.use_keyed_state(self.id.clone(), cx, |_, _| CopyState::default());
        let copied = state.read(cx).copied;
        // The word's motion: it fades in on the click, stands its
        // moment, and fades out at the end of it. Presence keeps the
        // word standing through the fade-out — and turns a re-click
        // mid-fade around — so nothing pops.
        let word = Presence::new(ElementId::from(copied_selector.clone()), copied)
            .transition(Transition::new(FADE_DURATION))
            .sample(window, cx);
        let text = self.text;
        // The wrapper anchors the word: the button stands in it, and
        // the word floats out of the flow beside it — the button never
        // moves when the word stands up.
        let mut control = div().relative().child(
            Button::new(self.id)
                .debug_selector(move || id_text)
                .ghost()
                .xsmall()
                .icon(IconName::Copy)
                .tooltip(self.tooltip)
                .accessibility_label(self.tooltip)
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                    // The click takes the stand over: the word
                    // stands, and this click's timer stands it down
                    // unless a newer click has taken it over first.
                    let clicks = state.update(cx, |state, cx| {
                        state.copied = true;
                        state.clicks += 1;
                        cx.notify();
                        state.clicks
                    });
                    let state = state.clone();
                    cx.spawn(async move |cx| {
                        cx.background_executor().timer(COPIED_DURATION).await;
                        state.update(cx, |state, cx| {
                            if state.clicks == clicks {
                                state.copied = false;
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }),
        );
        if word.should_render() {
            control = control.child(copied_word(&copied_selector, word.progress, cx));
        }
        control
    }
}

/// The "Copied!" word beside the button: the tooltip's own styling —
/// popover wash, border, radius — shrunk to the word, the file header's
/// copy control's own bubble. It floats out of the flow, clear of the
/// button's left edge, over whatever stands there — the button never
/// moves for the word. The word's own opacity rides the motion presence:
/// it fades in on the click and out at the end of its moment. The
/// selector carries the button's id, so every copy control's word stands
/// apart from the others'.
fn copied_word(selector: &str, opacity: f32, cx: &App) -> impl IntoElement {
    let selector = selector.to_owned();
    div()
        .debug_selector(move || selector)
        .absolute()
        .right_full()
        .mr_1()
        .top_0()
        // The word stands on one line whatever the offset leaves of
        // available width: a shrink-to-fit box beside the button has
        // no room to wrap in, and the word must not break to fit.
        .whitespace_nowrap()
        .opacity(opacity)
        .bg(cx.theme().popover)
        .text_color(cx.theme().popover_foreground)
        .border_1()
        .border_color(cx.theme().border)
        .rounded(cx.theme().radius)
        .py_0p5()
        .px_2()
        .text_xs()
        .child("Copied!")
}

#[cfg(test)]
mod tests {
    use super::*;

    use gpui_kit::{Context, Modifiers, Render, base::Root, component::v_flex};

    /// The host: one copy button standing in a window's root.
    struct Host;

    impl Render for Host {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            v_flex().child(copy_button("host-copy", "the text".to_owned(), "Copy it"))
        }
    }

    fn host(cx: &mut gpui_kit::TestAppContext) -> &mut gpui_kit::VisualTestContext {
        cx.update(gpui_kit::init);
        // Reduced motion: the word's fade settles on its first frame,
        // and the stands the tests read stand at their timer's edges.
        cx.update(|cx| cx.set_reduce_motion(true));
        let (_, cx) = cx.add_window_view(|window, cx| Root::new(cx.new(|_| Host), window, cx));
        cx
    }

    /// A host that rides motion: the fade test watches the word linger
    /// through its fade-out, and reduced motion would finish it at
    /// once instead.
    fn host_animated(cx: &mut gpui_kit::TestAppContext) -> &mut gpui_kit::VisualTestContext {
        cx.update(gpui_kit::init);
        let (_, cx) = cx.add_window_view(|window, cx| Root::new(cx.new(|_| Host), window, cx));
        cx
    }

    /// Step the virtual clock and draw the frames the motion rides: the
    /// fade's progress reads the test clock, and an animation frame only
    /// reaches the test window through a refresh.
    fn step(cx: &mut gpui_kit::VisualTestContext, duration: Duration) {
        cx.executor().advance_clock(duration);
        for _ in 0..3 {
            cx.cx.dispatcher.run_until_parked();
            cx.update(|window, cx| {
                window.refresh();
                _ = window.draw(cx);
            });
        }
    }

    /// Let the frames draw: the window draws the stand the click stood
    /// up, and the debug bounds follow the drawing.
    fn settle(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..3 {
            cx.cx.dispatcher.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
    }

    /// Let the clock run and the frames draw: the word's timer rides the
    /// background executor's clock, and the window draws the stand it
    /// takes down.
    fn advance(cx: &mut gpui_kit::VisualTestContext, duration: Duration) {
        cx.executor().advance_clock(duration);
        settle(cx);
    }

    /// The click carries the text to the clipboard and stands the
    /// "Copied!" word beside the button — the click's receipt. The word
    /// floats out of the flow: the button stands where it stood, clear
    /// of the word.
    #[gpui_kit::test]
    fn the_click_copies_and_the_word_stands(cx: &mut gpui_kit::TestAppContext) {
        let cx = host(cx);
        let before = cx
            .debug_bounds("host-copy")
            .expect("the copy button stands");
        cx.simulate_click(before.center(), Modifiers::default());
        settle(cx);
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            copied.as_deref(),
            Some("the text"),
            "the click carries the text to the clipboard"
        );
        let after = cx
            .debug_bounds("host-copy")
            .expect("the copy button stands");
        assert_eq!(after, before, "the word does not move the button");
        let word = cx
            .debug_bounds("host-copy-copied")
            .expect("the 'Copied!' word stands beside the button");
        // Beside the button's left edge and clear of it — never over
        // it, never in its flow.
        assert!(
            word.origin.x + word.size.width <= before.origin.x,
            "the word floats clear of the button: {word:?} vs {before:?}"
        );
        // The word stands whole on one line — the box never collapses
        // to a stack of letters.
        assert!(
            word.size.width > gpui_kit::px(30.) && word.size.height < gpui_kit::px(30.),
            "the word stands wide and one line tall: {word:?}"
        );
    }

    /// The word stands for its moment and then stands down: short of
    /// the moment it still stands, past it it is gone.
    #[gpui_kit::test]
    fn the_word_stands_down_after_its_moment(cx: &mut gpui_kit::TestAppContext) {
        let cx = host(cx);
        let button = cx
            .debug_bounds("host-copy")
            .expect("the copy button stands");
        cx.simulate_click(button.center(), Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("host-copy-copied").is_some(),
            "the word stands on the click"
        );
        // Short of the moment: the word still stands.
        advance(cx, Duration::from_millis(400));
        assert!(
            cx.debug_bounds("host-copy-copied").is_some(),
            "the word stands short of its moment"
        );
        // Past it: the word stands down.
        advance(cx, Duration::from_millis(200));
        assert!(
            cx.debug_bounds("host-copy-copied").is_none(),
            "the word stands down after its moment"
        );
    }

    /// The word does not pop out at the end of its moment: it lingers
    /// through its fade-out and stands down after it.
    #[gpui_kit::test]
    fn the_word_lingers_through_its_fade(cx: &mut gpui_kit::TestAppContext) {
        let cx = host_animated(cx);
        let button = cx
            .debug_bounds("host-copy")
            .expect("the copy button stands");
        cx.simulate_click(button.center(), Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("host-copy-copied").is_some(),
            "the word stands on the click"
        );
        // Past the moment, into the fade: the word still stands.
        step(cx, Duration::from_millis(550));
        assert!(
            cx.debug_bounds("host-copy-copied").is_some(),
            "the word lingers through its fade-out"
        );
        // Past the fade: the word stands down.
        step(cx, Duration::from_millis(300));
        assert!(
            cx.debug_bounds("host-copy-copied").is_none(),
            "the word stands down after its fade"
        );
    }

    /// Every click stands the word anew: a newer click takes the stand
    /// over, and its own timer holds the word past the older click's
    /// moment.
    #[gpui_kit::test]
    fn every_click_stands_the_word_anew(cx: &mut gpui_kit::TestAppContext) {
        let cx = host(cx);
        let button = cx
            .debug_bounds("host-copy")
            .expect("the copy button stands");
        cx.simulate_click(button.center(), Modifiers::default());
        settle(cx);
        // The second click lands short of the first click's moment.
        advance(cx, Duration::from_millis(250));
        assert!(
            cx.debug_bounds("host-copy-copied").is_some(),
            "the word stands from the first click"
        );
        cx.simulate_click(button.center(), Modifiers::default());
        settle(cx);
        // Past the first click's moment, the newer click's timer holds
        // the word.
        advance(cx, Duration::from_millis(300));
        assert!(
            cx.debug_bounds("host-copy-copied").is_some(),
            "the newer click holds the word past the older click's moment"
        );
        // Past the newer click's moment: the word stands down.
        advance(cx, Duration::from_millis(300));
        assert!(
            cx.debug_bounds("host-copy-copied").is_none(),
            "the word stands down after the newer click's moment"
        );
    }
}
