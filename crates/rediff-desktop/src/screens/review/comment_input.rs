//! The comment input: the one text surface every comment and reply
//! stands on — the inline draft beneath a commented line, the reply
//! beneath the comment it answers, the edit beneath the comment it
//! rewrites, the overview sheet's conversation box, and the review
//! section's review comment. One component rides them all, so the
//! shape never drifts from surface to surface.
//!
//! The box is a text input with GitHub's two tabs over it — **Write**
//! and **Preview**. At rest it is the plain single-line input it looks
//! like: no tabs, one row. The cursor's entering stands the tabs up
//! and expands the box to a few more rows under a keyed Base
//! transition, and it keeps growing with the text as the comment is
//! typed — the growth standing at once, for an animated viewport
//! trailing the text is the window where the editor's scrollbar
//! flashes and the caret's reveal jumps it. The cursor's leaving folds
//! them both back — the expansion retargets from its sampled height
//! mid-flight, so a click in and out never snaps. The Preview tab
//! stands the box's own text
//! up as Markdown through the page's one pipeline —
//! [`render_body_segments`](super::view::render_body_segments) with
//! the emoji shortcodes stood up first — expanded to its content's
//! full size, the way a posted comment renders rather than a fixed
//! scrollable pane: GFM whole, and the `<details>` blocks foldable
//! on the screen's own fold state, the box's handle riding along for
//! the toggle.
//!
//! The box owns its standing state: the tab rides the entity, and the
//! expansion samples the text state's focus handle every render — a
//! subscription standing with the entity re-renders it on the cursor's
//! entering and leaving, on every change of the text — the growth
//! riding the wrapped row count, woken with the keystroke — and on the
//! state's settled geometry, so no surface wires focus or growth by
//! hand. Sampling the handle, rather than riding the focus events
//! alone, is what stands a composer that opens focused up: its
//! autofocus lands before the element first renders, so the event
//! never arrives. The text itself stays the textarea's:
//! [`CommentInput::value`] and [`CommentInput::set_value`] ride through
//! to the state every handler reads and prefills, and [`Focusable`]
//! hands the state's handle out.

use gpui_kit::{
    App, Context, Entity, Focusable, InteractiveElement as _, IntoElement, MouseButton, Render,
    SharedString, Subscription, WeakEntity, Window,
    base::{Transition, transition},
    component::{
        ActiveTheme as _, Sizable as _, Size,
        input::{InputEvent, Textarea, TextareaState},
        tab::{Tab, TabBar},
        v_flex,
    },
    div,
    prelude::*,
    px,
};

use super::ReviewScreen;
use crate::entity;

/// The rows the box stands at while the cursor stands in it: a few
/// rows over the one the at-rest box carries — the room a comment
/// wants, short enough to leave the diff beneath it in view.
const EXPANDED_ROWS: usize = 4;

/// The line-height metric the input frame sets on its text, in rems —
/// the textarea's own row unit. The frame's resolved line height is
/// read off the text state once it has laid out; this is the metric's
/// shape before that first layout, so the resting box stands at its
/// true height from the first frame.
const FRAME_LINE_HEIGHT_REMS: f32 = 1.25;

/// The input frame's border: a pixel per side, inside the box's height.
const FRAME_BORDER_PX: f32 = 1.0;

/// The tab the box stands on: the writing surface or its rendering.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CommentTab {
    Write,
    Preview,
}

/// The comment input: a text box under its Write/Preview tabs, the
/// text state owned beside it and the tab owned here — the expansion
/// samples the text state's focus handle at render rather than standing
/// as state of its own.
pub(super) struct CommentInput {
    /// The text surface: the Write tab's textarea. The handlers read
    /// and prefill through [`CommentInput::value`] and
    /// [`CommentInput::set_value`]; the state re-renders itself as it
    /// is typed into, the box around it standing still.
    input: Entity<TextareaState>,
    /// The subscription that wakes the box: the text state's focus
    /// changes stand the expansion up or fold it back, and its changes
    /// keep it growing with the text as it is typed. The render samples
    /// the focus handle; this only re-renders on the cue. Never read —
    /// it stands only to be dropped with the entity.
    _input_sub: Subscription,
    /// The observation that wakes the box on the text state's geometry:
    /// the wrapped row count stands unwrapped until the state lays out
    /// against the box's width — the first frame of a prefilled box, the
    /// rewrap a width change brings — and this reads the wrapped count
    /// in once the layout lands. Never read — it stands only to be
    /// dropped with the entity.
    _geometry_obs: Subscription,
    /// The screen's handle, for the Preview tab's `<details>` folds:
    /// the block's stand rides the screen's own [`ReviewScreen`]'s fold
    /// state and its toggle, the one footing every GitHub body stands
    /// on. `None` for a box that stands outside a review — the test
    /// harness's — whose preview then folds nothing by hand.
    weak: Option<WeakEntity<ReviewScreen>>,
    /// The screen's observation: the screen's every notification
    /// re-renders the box through it, so a details fold toggled in the
    /// Preview stands reflected at once. Never read — it stands only
    /// to be dropped with the entity.
    _observation: Option<Subscription>,
    /// A mouse button is pressed inside the box. The click on a tab
    /// blurs the textarea on its mousedown, which would fold the box —
    /// and the tab bar the mouseup needs to land on — away before the
    /// click completes. Riding the press through to the release keeps
    /// the box active across the gesture, so the tab click lands.
    pointer_down: bool,
    /// The standing the last render sampled: whether the cursor was in
    /// the box, the Preview tab picked, or a press riding through. A
    /// change of it is the ceremony, and the ceremony rides the
    /// transition.
    was_active: bool,
    /// The wrapped row count the last render stood the growth at: a
    /// change of it is the text's own growth, and the growth stands at
    /// once. Read on every render, standing or not.
    last_rows: usize,
    /// The height channel's standing: true rides the transition — the
    /// cursor's entering and leaving — false stands at once, the text's
    /// own growth. A render with neither the standing nor the rows
    /// changed holds it, so an animation under way is not snapped by a
    /// wake that carries no height of its own.
    ceremony: bool,
    /// The tab the box stands on.
    tab: CommentTab,
}

impl CommentInput {
    /// A comment input standing on a fresh text state: the placeholder
    /// the at-rest box carries, the tab at Write, the box folded to
    /// its one row until the cursor enters. The screen's handle rides
    /// along for the Preview tab's details folds — `None` stands a box
    /// outside a review, whose preview folds nothing by hand.
    pub(super) fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        placeholder: impl Into<SharedString>,
        weak: Option<WeakEntity<ReviewScreen>>,
    ) -> Self {
        let input = cx.new(|cx| TextareaState::new(window, cx).placeholder(placeholder));
        // The box's wake-up: neither a focus change nor a keystroke on
        // the text state wakes this entity on its own, so the
        // subscription re-renders the box on the cursor's entering and
        // leaving — the render samples the handle's focus to stand the
        // height channel up or fold it back — and on every change, so
        // the box keeps growing with the text as it is typed.
        let input_sub = cx.subscribe(&input, |_this, _input, ev: &InputEvent, cx| {
            if matches!(
                ev,
                InputEvent::Focus | InputEvent::Blur | InputEvent::Change
            ) {
                cx.notify();
            }
        });
        // The geometry's wake-up: the wrapped row count knows the box's
        // width only once the text state has laid out against it — the
        // first frame of a prefilled box, and every rewrap a width change
        // brings, read the count unwrapped until the layout lands. The
        // state wakes when its geometry settles, and this observation
        // reads the wrapped count in: the render that follows stands the
        // growth at the rows the text truly takes.
        let geometry_obs = cx.observe(&input, |_this, _input, cx| cx.notify());
        // The screen's observation: a details fold toggled in the
        // Preview stands on the screen's state, so the screen's every
        // notification re-renders the box to reflect it — the sheet's
        // own footing for reading the screen.
        let observation = weak
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .map(|screen| cx.observe(&screen, |_this, _screen, cx| cx.notify()));
        Self {
            input,
            _input_sub: input_sub,
            _geometry_obs: geometry_obs,
            weak,
            _observation: observation,
            pointer_down: false,
            was_active: false,
            last_rows: 0,
            ceremony: false,
            tab: CommentTab::Write,
        }
    }

    /// The box's text — the textarea's own value, for every save and
    /// post the composers carry.
    pub(super) fn value(&self, cx: &App) -> SharedString {
        self.input.read(cx).value()
    }

    /// Stand the box's text up — the edit composers' prefill and the
    /// posts' emptying ride it. The text state's own set emits no change
    /// event, so the box is woken here by hand: the render that follows
    /// stands the height up to the prefilled text's worth.
    pub(super) fn set_value(
        &self,
        value: impl Into<gpui_kit::base::input::InputContent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.input
            .update(cx, |input, cx| input.set_value(value, window, cx));
        cx.notify();
    }
}

impl Focusable for CommentInput {
    fn focus_handle(&self, cx: &App) -> gpui_kit::FocusHandle {
        self.input.read(cx).focus_handle(cx)
    }
}

impl Render for CommentInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let id = cx.entity_id();
        // The cursor's standing is the expansion's source of truth,
        // sampled off the handle: a composer that opens focused — the
        // inline draft's autofocus — is focused before its element
        // first renders, so the focus event never reaches the
        // subscription, and sampling here stands the box up on that
        // first render too.
        let cursor_in = self.input.read(cx).focus_handle(cx).is_focused(window);
        // The box stands active while the cursor is in it, the Preview
        // tab is picked, or a mouse button is pressed inside it — the
        // state the tabs rise and fall with. At rest the box is the
        // plain input it looks like: no tabs, one row. The press
        // riding through matters: a tab's mousedown blurs the textarea,
        // and without the press holding the box open the bar would fold
        // away before the click's mouseup could land on it.
        let active = cursor_in || self.tab == CommentTab::Preview || self.pointer_down;
        // The height channel: one per box, keyed by the entity, so two
        // composers standing side by side never share a retained
        // value. The target stands off the active state — the Preview
        // tab renders at the expanded height whatever the cursor does,
        // the Write box folds back when it leaves.
        let line_height = self
            .input
            .read(cx)
            .line_height()
            .unwrap_or_else(|| window.rem_size() * FRAME_LINE_HEIGHT_REMS);
        // The box's chrome around its rows: the textarea frame's own
        // vertical padding and its pixel-per-side border. Read off the
        // size tier the textarea stands at, so the two never drift.
        let chrome = Size::Medium.input_py() * 2.0 + px(FRAME_BORDER_PX * 2.0);
        let folded = line_height + chrome;
        // The row count is a small constant — the cast loses nothing.
        #[allow(clippy::cast_precision_loss)]
        let expanded = line_height * EXPANDED_ROWS as f32 + chrome;
        // While the box stands active it keeps growing with the text as
        // it is typed: the display map's wrapped row count — the hard
        // lines and their soft wraps together — over the expanded rows'
        // floor. The count is the state's own, woken with every edit, so
        // the row a keystroke added or a backspace took stands in the
        // very render that carries it. The laid-out scroll height cannot
        // stand here in its place: it fits itself to the box's own
        // bounds, so a shrunk text would read at the grown box's height
        // and hold the box there for good.
        let input = self.input.read(cx);
        let rows = input.display_map().wrap_row_count();
        let target = if active {
            #[allow(clippy::cast_precision_loss)]
            let grown = line_height * rows as f32 + chrome;
            if grown > expanded { grown } else { expanded }
        } else {
            folded
        };
        // The ceremony's standing apart from the text's: a change of the
        // standing — the cursor's entering or leaving — is the ceremony,
        // and it rides the transition. A change of the wrapped rows is
        // the text's own growth, and it stands at once: an animated
        // viewport trailing the text leaves a window in which the
        // editor's scrollbar flashes and the caret's reveal jumps the
        // text inside the box. A render with neither changed — the
        // geometry observation's stray wake, carrying no height of its
        // own — holds the policy in flight, so an animation under way
        // is not snapped by a wake that moves nothing.
        let active_changed = self.was_active != active;
        let text_changed = rows != self.last_rows;
        self.was_active = active;
        self.last_rows = rows;
        if active_changed {
            self.ceremony = true;
        } else if text_changed {
            self.ceremony = false;
        }
        let motion = cx.theme().motion_tokens();
        let height = transition(
            (id.as_u64(), "comment-input-height"),
            target,
            if self.ceremony {
                Transition::new(motion.duration_fast).easing(motion.easing_move.clone())
            } else {
                Transition::new(std::time::Duration::ZERO)
            },
            window,
            cx,
        );

        v_flex()
            .debug_selector(move || format!("comment-input-{}", id.as_u64()))
            .gap_1()
            // The press riding through: a button pressed anywhere in the
            // box — the textarea or its own tabs — holds it open until
            // the release, so a tab's mousedown blur never folds the bar
            // away from under the mouseup that completes the click. The
            // capture phase carries it: the tab bar swallows the bubble
            // phase, so a bubble listener over the tabs never fires, but
            // the capture phase runs before the bar handles anything.
            // The up-out catch clears the press when the release lands
            // outside the box, so the flag never sticks.
            .capture_any_mouse_down(cx.listener(|this, _ev, _window, cx| {
                if !this.pointer_down {
                    this.pointer_down = true;
                    cx.notify();
                }
            }))
            .capture_any_mouse_up(cx.listener(|this, _ev, _window, cx| {
                if this.pointer_down {
                    this.pointer_down = false;
                    cx.notify();
                }
            }))
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _ev, _window, cx| {
                    if this.pointer_down {
                        this.pointer_down = false;
                        cx.notify();
                    }
                }),
            )
            .when(active, |this| this.child(self.tab_bar(id, cx)))
            .when(self.tab == CommentTab::Write, |this| {
                // The textarea stands at the animated height, clipping
                // its own overflow: the box grows and folds over the
                // clipped edge while the cursor's in and out — the
                // height channel carries the standing, the rows' own
                // count standing aside.
                this.child(
                    div()
                        .debug_selector(move || format!("comment-write-{}", id.as_u64()))
                        .child(
                            Textarea::new(&self.input)
                                .w_full()
                                .h(height)
                                .overflow_hidden(),
                        ),
                )
            })
            .when(self.tab == CommentTab::Preview, |this| {
                this.child(self.preview_surface(id, cx))
            })
    }
}

impl CommentInput {
    /// The tab bar over the box: Write and Preview, GitHub's pair, at
    /// the compact tier. The click stands the picked tab up — the
    /// surface beneath swaps to it.
    fn tab_bar(&self, id: gpui_kit::EntityId, cx: &Context<Self>) -> impl IntoElement {
        let selected = match self.tab {
            CommentTab::Write => 0,
            CommentTab::Preview => 1,
        };
        TabBar::new(("comment-tabs", id.as_u64()))
            .underline()
            .xsmall()
            .selected_index(selected)
            .on_click(cx.listener(|this, ix: &usize, window, cx| {
                let tab = if *ix == 1 {
                    CommentTab::Preview
                } else {
                    CommentTab::Write
                };
                if this.tab != tab {
                    this.tab = tab;
                    cx.notify();
                }
                // Write stands the cursor back in the textarea: the
                // click that meant to write keeps the box active, and
                // the tabs don't fall with it. Preview leaves the
                // textarea be — its surface stands on the tab's own
                // pick, not the cursor.
                if tab == CommentTab::Write {
                    this.input.focus_handle(cx).focus(window, cx);
                }
            }))
            .children([
                Tab::new()
                    .label("Write")
                    .debug_selector(move || format!("comment-tab-write-{}", id.as_u64())),
                Tab::new()
                    .label("Preview")
                    .debug_selector(move || format!("comment-tab-preview-{}", id.as_u64())),
            ])
    }

    /// The Preview surface: the box's own text stood up as Markdown —
    /// the emoji shortcodes first, GitHub's order — expanded to its
    /// content's full size, the way a posted comment renders, rather
    /// than trapped in a fixed scrollable pane. The view rides the
    /// page's one pipeline [`render_body_segments`](super::view::render_body_segments),
    /// the same one every GitHub body stands on — so GFM stands whole
    /// and the `<details>` blocks rise as foldable boxes. The screen's
    /// fold state carries over: a draft's blocks fold on the footing
    /// the posted comments stand on, the owner namespace keeping the
    /// draft's folds from colliding with any body's.
    fn preview_surface(&self, id: gpui_kit::EntityId, cx: &App) -> impl IntoElement {
        let text = self.input.read(cx).value();
        let body = super::discussion::replace_emoji_shortcodes(&text);
        let muted = cx.theme().muted_foreground;
        let empty = body.trim().is_empty();
        // The screen's fold state, read at the render: the Preview's
        // details blocks stand on the screen's own map and toggle. A
        // box outside a review stands on an empty map — its blocks
        // stand, folding by hand none.
        let details_open =
            entity::read_weak(self.weak.as_ref(), cx, |screen| screen.details_open.clone())
                .unwrap_or_default();
        // The owner namespace: the draft's folds key apart from every
        // GitHub body's, the two never sharing keyed state.
        let owner = format!("comment-preview-{}", id.as_u64());
        div()
            .debug_selector(move || format!("comment-preview-{}", id.as_u64()))
            .border_1()
            .border_color(cx.theme().input)
            .rounded(cx.theme().radius)
            .bg(cx.theme().input_background())
            .px(Size::Medium.input_px())
            .py(Size::Medium.input_py())
            .when(empty, |this| {
                this.child(
                    div()
                        .debug_selector(move || format!("comment-preview-empty-{}", id.as_u64()))
                        .text_sm()
                        .text_color(muted)
                        .child("Nothing to preview yet."),
                )
            })
            .when(!empty, |this| {
                this.child(
                    div()
                        .debug_selector(move || format!("comment-preview-body-{}", id.as_u64()))
                        .child(super::view::render_body_segments(
                            &body,
                            &owner,
                            "",
                            &details_open,
                            self.weak.as_ref(),
                            cx,
                        )),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{
        AppContext as _, Context, Entity, Focusable as _, IntoElement, Modifiers, Render, Window,
        component::{
            input::{Textarea, TextareaState},
            v_flex,
        },
        div,
        prelude::*,
        px, rems,
    };

    use super::{CommentInput, EXPANDED_ROWS};

    /// The harness: one comment input under test, a field to steal the
    /// cursor away (the blur the fold stands on), and two reference
    /// textareas a row apart — the line height the expansion's geometry
    /// is measured against, read off the same font the box rides.
    struct Harness {
        input: Entity<CommentInput>,
        away: Entity<TextareaState>,
        ref_row_1: Entity<TextareaState>,
        ref_row_2: Entity<TextareaState>,
    }

    impl Render for Harness {
        fn render(&mut self, _: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            v_flex()
                .child(
                    div()
                        .debug_selector(|| "harness-box".to_owned())
                        .child(self.input.clone()),
                )
                .child(
                    div()
                        .debug_selector(|| "harness-away".to_owned())
                        .w(rems(10.))
                        .child(Textarea::new(&self.away).w_full().h(rems(2.))),
                )
                .child(
                    div()
                        .debug_selector(|| "ref-row-1".to_owned())
                        .w(rems(10.))
                        .child(Textarea::new(&self.ref_row_1).w_full()),
                )
                .child(
                    div()
                        .debug_selector(|| "ref-row-2".to_owned())
                        .w(rems(10.))
                        .child(Textarea::new(&self.ref_row_2).w_full()),
                )
        }
    }

    /// Park the executor and draw: layout settles over frames, and the
    /// channel's frames ride the window's.
    fn settle(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
    }

    fn height(cx: &mut gpui_kit::VisualTestContext, selector: &'static str) -> f32 {
        let bounds = cx.debug_bounds(selector).expect("the target draws");
        f32::from(bounds.size.height)
    }

    /// A `'static` selector for the reads above: `debug_bounds` demands
    /// one and the box's own selectors carry the entity's id — the test
    /// owns the string for its whole run.
    fn leak(text: &str) -> &'static str {
        Box::leak(text.to_owned().into_boxed_str())
    }

    /// The harness over a fresh window: reduced motion on, so the
    /// height channel snaps to its target and the test reads endpoints
    /// rather than mid-flight frames — the animation itself stands on
    /// the framework's own footing. Returns the box, its entity's id —
    /// the selectors carry it — and the window's test context.
    fn harness(
        cx: &mut gpui_kit::TestAppContext,
    ) -> (Entity<CommentInput>, u64, &mut gpui_kit::VisualTestContext) {
        cx.update(gpui_kit::init);
        cx.update(|cx| cx.set_reduce_motion(true));
        let (view, vcx) = cx.add_window_view(|window, cx| Harness {
            input: cx.new(|cx| CommentInput::new(window, cx, "Write a reply…", None)),
            away: cx.new(|cx| TextareaState::new(window, cx)),
            ref_row_1: cx.new(|cx| TextareaState::new(window, cx)),
            ref_row_2: cx.new(|cx| TextareaState::new(window, cx).rows(2)),
        });
        // The window stands active, as the running app's does: a
        // headless window starts inactive, and the focus events stand
        // zeroed while it is — the subscription re-renders on them,
        // the cue the box stands up and folds by in the app.
        vcx.update(|window, _| window.activate_window());
        let id = vcx.update(|_, cx| view.read(cx).input.entity_id().as_u64());
        let input = vcx.update(|_, cx| view.read(cx).input.clone());
        settle(vcx);
        (input, id, vcx)
    }

    /// The box's own text stood up through its entity, the way a
    /// reviewer's stroke lands it.
    fn type_into_box(
        cx: &mut gpui_kit::VisualTestContext,
        input: &Entity<CommentInput>,
        text: &str,
    ) {
        let input = input.clone();
        let text = text.to_owned();
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.set_value(text.as_str(), window, cx);
            });
        });
    }

    /// The box stands at rest the plain input it looks like — no tabs,
    /// the textarea folded to its one row; the cursor's entering stands
    /// the tabs up and the textarea by the expanded rows' worth; the
    /// cursor's leaving (a click into the field away) folds them both
    /// back. The textarea itself is the measure — the tab bar rides
    /// above it only while the box stands active.
    #[gpui_kit::test]
    fn the_box_folds_at_rest_and_stands_up_under_the_cursor(cx: &mut gpui_kit::TestAppContext) {
        let (_input, id, cx) = harness(cx);
        let write = leak(&format!("comment-write-{id}"));
        let tab = leak(&format!("comment-tab-write-{id}"));
        // At rest: the plain input — the textarea folded, no tabs stood.
        assert!(
            cx.debug_bounds(tab).is_none(),
            "the tabs wait for the cursor at rest"
        );
        let folded = height(cx, write);
        // The line height off the references: one row apart.
        let line_height = height(cx, "ref-row-2") - height(cx, "ref-row-1");
        assert!(line_height > 0., "the references stand a row apart");

        // The cursor enters: the click lands in the textarea — the box
        // stands as nothing but the textarea at rest, so the bottom
        // edge is the textarea's own — and the tabs stand up with the
        // textarea standing by the rows the expansion adds.
        let box_bounds = cx.debug_bounds("harness-box").expect("the box draws");
        let click_at = gpui_kit::point(
            box_bounds.origin.x + px(f32::from(box_bounds.size.width) / 2.0),
            box_bounds.origin.y + px(f32::from(box_bounds.size.height) - 8.0),
        );
        cx.simulate_click(click_at, Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds(tab).is_some(),
            "the cursor's entering stands the tabs up"
        );
        let expanded = height(cx, write);
        // The rows the expansion adds, in line heights — the row count
        // is a small constant, the cast loses nothing.
        #[allow(clippy::cast_precision_loss)]
        let added = EXPANDED_ROWS as f32 - 1.0;
        let expected = line_height.mul_add(added, folded);
        assert!(
            (expanded - expected).abs() < 1.0,
            "the cursor's entering stands the textarea up: folded={folded}, expanded={expanded}, expected={expected}"
        );

        // The cursor leaves: the click into the field away blurs the
        // box, and the textarea and its tabs fold back down together.
        let away = cx
            .debug_bounds("harness-away")
            .expect("the away field draws");
        cx.simulate_click(away.center(), Modifiers::default());
        settle(cx);
        let refolded = height(cx, write);
        assert!(
            (refolded - folded).abs() < 1.0,
            "the cursor's leaving folds the textarea back: {refolded} vs {folded}"
        );
        assert!(
            cx.debug_bounds(tab).is_none(),
            "the cursor's leaving folds the tabs back"
        );
    }

    /// A composer that opens with the cursor already in it — the inline
    /// draft's autofocus, which focuses the handle programmatically
    /// rather than by a click into a rendered box — stands up on the
    /// render that follows, just as a click stands it up: the tabs rise
    /// and the textarea expands by the rows.
    #[gpui_kit::test]
    fn a_composer_that_opens_focused_stands_up(cx: &mut gpui_kit::TestAppContext) {
        let (input, id, cx) = harness(cx);
        let write = leak(&format!("comment-write-{id}"));
        let tab = leak(&format!("comment-tab-write-{id}"));
        let folded = height(cx, write);
        // The line height off the references: one row apart.
        let line_height = height(cx, "ref-row-2") - height(cx, "ref-row-1");
        assert!(line_height > 0., "the references stand a row apart");

        // The autofocus: the handle focused the way the composers open
        // it — no click into an already-rendered box — and the notify
        // that rides the open, standing the box up on its next render.
        cx.update(|window, cx| {
            input.focus_handle(cx).focus(window, cx);
            input.update(cx, |_, cx| cx.notify());
        });
        settle(cx);

        assert!(
            cx.debug_bounds(tab).is_some(),
            "the focused composer stands the tabs up"
        );
        let opened = height(cx, write);
        // The rows the expansion adds, in line heights — the row count
        // is a small constant, the cast loses nothing.
        #[allow(clippy::cast_precision_loss)]
        let added = EXPANDED_ROWS as f32 - 1.0;
        let expected = line_height.mul_add(added, folded);
        assert!(
            (opened - expected).abs() < 1.0,
            "a composer that opens focused stands up: folded={folded}, opened={opened}, expected={expected}"
        );
    }

    /// The Preview tab stands the box's own text up as Markdown through
    /// the page's pipeline — the writing surface folds away while it
    /// stands, and the Write tab stands it back.
    #[gpui_kit::test]
    fn the_preview_tab_stands_the_box_s_own_text_up(cx: &mut gpui_kit::TestAppContext) {
        let (input, id, cx) = harness(cx);
        let preview = leak(&format!("comment-preview-{id}"));
        let write = leak(&format!("comment-write-{id}"));
        let preview_tab = leak(&format!("comment-tab-preview-{id}"));
        let write_tab = leak(&format!("comment-tab-write-{id}"));
        let empty_hint = leak(&format!("comment-preview-empty-{id}"));
        let body = leak(&format!("comment-preview-body-{id}"));

        // The tabs stand only with the box active: the cursor enters
        // first — a click into the textarea at rest — and the pair rises.
        let box_bounds = cx.debug_bounds("harness-box").expect("the box draws");
        let click_at = gpui_kit::point(
            box_bounds.origin.x + px(f32::from(box_bounds.size.width) / 2.0),
            box_bounds.origin.y + px(f32::from(box_bounds.size.height) - 8.0),
        );
        cx.simulate_click(click_at, Modifiers::default());
        settle(cx);

        // The empty box's Preview stands the hint, not a body.
        let tab = cx.debug_bounds(preview_tab).expect("the Preview tab draws");
        cx.simulate_click(tab.center(), Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds(empty_hint).is_some(),
            "the empty box's preview stands the hint"
        );
        assert!(
            cx.debug_bounds(body).is_none(),
            "the empty box's preview stands no body"
        );

        // The text stands up, and the Preview rides it.
        let tab = cx.debug_bounds(write_tab).expect("the Write tab draws");
        cx.simulate_click(tab.center(), Modifiers::default());
        settle(cx);
        type_into_box(cx, &input, "**bold** words");
        let tab = cx.debug_bounds(preview_tab).expect("the Preview tab draws");
        cx.simulate_click(tab.center(), Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds(preview).is_some(),
            "the preview surface stands over the box"
        );
        assert!(
            cx.debug_bounds(write).is_none(),
            "the writing surface folds away while the preview stands"
        );
        assert!(
            cx.debug_bounds(body).is_some(),
            "the box's own text rides the preview"
        );

        // And back: the Write tab stands the box up again.
        let tab = cx.debug_bounds(write_tab).expect("the Write tab draws");
        cx.simulate_click(tab.center(), Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds(write).is_some(),
            "the Write tab stands the writing surface back"
        );
        assert!(
            cx.debug_bounds(preview).is_none(),
            "the preview folds away with it"
        );
    }

    /// The Preview stands a `<details>` block up as the foldable box the
    /// page's one pipeline raises — the complaint that details did not
    /// render in the preview, now riding [`render_body_segments`] rather
    /// than the bare Markdown view. The box outside a review stands on
    /// an empty fold map, so the block rises closed by its own default.
    #[gpui_kit::test]
    fn the_preview_stands_a_details_block_up(cx: &mut gpui_kit::TestAppContext) {
        let (input, id, cx) = harness(cx);
        // The block's box: the owner namespace carries the entity's id,
        // and the block's path within the body is `0` at the top.
        let details_box = leak(&format!("details-box-comment-preview-{id}/0"));
        // Activate the box so the tabs rise.
        let box_bounds = cx.debug_bounds("harness-box").expect("the box draws");
        let click_at = gpui_kit::point(
            box_bounds.origin.x + px(f32::from(box_bounds.size.width) / 2.0),
            box_bounds.origin.y + px(f32::from(box_bounds.size.height) - 8.0),
        );
        cx.simulate_click(click_at, Modifiers::default());
        settle(cx);
        // A details block in the box's own text.
        type_into_box(
            cx,
            &input,
            "<details><summary>Click me</summary>hidden body</details>",
        );
        // The Preview tab stands it up.
        let preview_tab = leak(&format!("comment-tab-preview-{id}"));
        let tab = cx.debug_bounds(preview_tab).expect("the Preview tab draws");
        cx.simulate_click(tab.center(), Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds(details_box).is_some(),
            "the preview stands the details block up as a foldable box"
        );
    }

    /// The Preview expands to its content's full size — the way a posted
    /// comment renders — rather than sitting in a fixed scrollable pane.
    /// The same box stands a short body low and a tall body high: the
    /// height rides the content, not a capped channel.
    #[gpui_kit::test]
    fn the_preview_expands_to_its_content(cx: &mut gpui_kit::TestAppContext) {
        let (input, id, cx) = harness(cx);
        let preview = leak(&format!("comment-preview-{id}"));
        let preview_tab = leak(&format!("comment-tab-preview-{id}"));
        let write_tab = leak(&format!("comment-tab-write-{id}"));
        // Activate the box so the tabs rise.
        let box_bounds = cx.debug_bounds("harness-box").expect("the box draws");
        let click_at = gpui_kit::point(
            box_bounds.origin.x + px(f32::from(box_bounds.size.width) / 2.0),
            box_bounds.origin.y + px(f32::from(box_bounds.size.height) - 8.0),
        );
        cx.simulate_click(click_at, Modifiers::default());
        settle(cx);
        // A short body stands the preview low.
        type_into_box(cx, &input, "tiny");
        let tab = cx.debug_bounds(preview_tab).expect("the Preview tab draws");
        cx.simulate_click(tab.center(), Modifiers::default());
        settle(cx);
        let short_h = height(cx, preview);
        // Back to Write, a tall body, and the Preview again.
        let tab = cx.debug_bounds(write_tab).expect("the Write tab draws");
        cx.simulate_click(tab.center(), Modifiers::default());
        settle(cx);
        type_into_box(
            cx,
            &input,
            "one\n\ntwo\n\nthree\n\nfour\n\nfive\n\nsix\n\nseven\n\neight",
        );
        let tab = cx.debug_bounds(preview_tab).expect("the Preview tab draws");
        cx.simulate_click(tab.center(), Modifiers::default());
        settle(cx);
        let tall_h = height(cx, preview);
        assert!(
            tall_h > short_h,
            "the preview expands to its content: short={short_h}, tall={tall_h}"
        );
    }

    /// The Write box keeps growing with the text as the comment is
    /// typed: past the expanded rows' floor the height rides the lines
    /// typed, so the cursor's row never falls below the clipped edge.
    #[gpui_kit::test]
    fn the_box_grows_as_the_comment_is_typed(cx: &mut gpui_kit::TestAppContext) {
        let (input, id, cx) = harness(cx);
        let write = leak(&format!("comment-write-{id}"));
        // Activate the box: the empty box stands at the expanded rows.
        let box_bounds = cx.debug_bounds("harness-box").expect("the box draws");
        let click_at = gpui_kit::point(
            box_bounds.origin.x + px(f32::from(box_bounds.size.width) / 2.0),
            box_bounds.origin.y + px(f32::from(box_bounds.size.height) - 8.0),
        );
        cx.simulate_click(click_at, Modifiers::default());
        settle(cx);
        let at_floor = height(cx, write);
        // Type past the expanded rows: the box keeps growing with them.
        type_into_box(cx, &input, "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight");
        settle(cx);
        let grown = height(cx, write);
        assert!(
            grown > at_floor,
            "the box grows as the comment is typed: floor={at_floor}, grown={grown}"
        );
    }

    /// The box stands back down when the lines go away: the growth rides
    /// the wrapped row count, woken with every edit, so a backspace's
    /// row lands in the very render that carries it — the box never
    /// holds the grown height over a shrunk text.
    #[gpui_kit::test]
    fn the_box_folds_back_when_the_lines_go_away(cx: &mut gpui_kit::TestAppContext) {
        let (input, id, cx) = harness(cx);
        let write = leak(&format!("comment-write-{id}"));
        // Activate the box: the empty box stands at the expanded rows.
        let box_bounds = cx.debug_bounds("harness-box").expect("the box draws");
        let click_at = gpui_kit::point(
            box_bounds.origin.x + px(f32::from(box_bounds.size.width) / 2.0),
            box_bounds.origin.y + px(f32::from(box_bounds.size.height) - 8.0),
        );
        cx.simulate_click(click_at, Modifiers::default());
        settle(cx);
        let at_floor = height(cx, write);
        // Grow past the floor, then delete back below it: the box stands
        // back down to the floor it grew from.
        type_into_box(cx, &input, "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight");
        settle(cx);
        let grown = height(cx, write);
        assert!(
            grown > at_floor,
            "the box grows with the typed lines: floor={at_floor}, grown={grown}"
        );
        type_into_box(cx, &input, "one\ntwo");
        settle(cx);
        let folded_back = height(cx, write);
        assert_eq!(
            folded_back, at_floor,
            "the box stands back down when the lines go away: grown={grown}, folded_back={folded_back}, floor={at_floor}"
        );
    }

    /// The growth counts the soft wraps, not just the hard lines: one
    /// long line wrapping past the expanded rows stands the box up by
    /// the rows the text truly takes — the hard count alone would leave
    /// it at the floor with the wraps clipped below.
    #[gpui_kit::test]
    fn the_box_stands_a_wrapped_line_up(cx: &mut gpui_kit::TestAppContext) {
        let (input, id, cx) = harness(cx);
        let write = leak(&format!("comment-write-{id}"));
        let box_bounds = cx.debug_bounds("harness-box").expect("the box draws");
        let click_at = gpui_kit::point(
            box_bounds.origin.x + px(f32::from(box_bounds.size.width) / 2.0),
            box_bounds.origin.y + px(f32::from(box_bounds.size.height) - 8.0),
        );
        cx.simulate_click(click_at, Modifiers::default());
        settle(cx);
        let at_floor = height(cx, write);
        // One hard line, long enough to wrap past the expanded rows.
        let long_line = "word ".repeat(400);
        type_into_box(cx, &input, &long_line);
        settle(cx);
        let wrapped = height(cx, write);
        assert!(
            wrapped > at_floor,
            "the wrapped line stands the box up: floor={at_floor}, wrapped={wrapped}"
        );
    }

    /// The growth a keystroke brings stands at once — an animated
    /// viewport trailing the text leaves a window where the editor's
    /// scrollbar flashes and the caret's reveal jumps the text inside
    /// the box — while the cursor's entering keeps the ceremony of the
    /// transition. Motion on, the fake clock stepped: the expansion
    /// reads mid-flight, the growth reads in a single frame.
    #[gpui_kit::test]
    fn the_growth_stands_at_once_and_the_ceremony_ride(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        // Motion on — the harness default snaps every stand, and the
        // distinction under test is what the snap hides.
        cx.update(|cx| cx.set_reduce_motion(false));
        let (view, vcx) = cx.add_window_view(|window, cx| Harness {
            input: cx.new(|cx| CommentInput::new(window, cx, "Write a reply…", None)),
            away: cx.new(|cx| TextareaState::new(window, cx)),
            ref_row_1: cx.new(|cx| TextareaState::new(window, cx)),
            ref_row_2: cx.new(|cx| TextareaState::new(window, cx).rows(2)),
        });
        vcx.update(|window, _| window.activate_window());
        let id = vcx.update(|_, cx| view.read(cx).input.entity_id().as_u64());
        let input = vcx.update(|_, cx| view.read(cx).input.clone());
        let write = leak(&format!("comment-write-{id}"));

        // One frame: advance the fake clock past a slice of the fast
        // duration — outside any update borrow, or a timer task landing
        // inside one wedges the App's RefCell — deliver the animation
        // frame, and draw. The executor is left unparked on purpose:
        // parking advances the clock to the next pending timer — the
        // blink cursor's, once the cursor stands in the box — and that
        // jump would run the ceremony past its mid-flight frames.
        let step = |vcx: &mut gpui_kit::VisualTestContext| {
            vcx.cx
                .background_executor
                .advance_clock(std::time::Duration::from_millis(30));
            vcx.update(|window, cx| {
                window.simulate_next_frame(cx);
                _ = window.draw(cx);
            });
        };
        settle(vcx);
        let at_rest = height(vcx, write);
        // The cursor's entering: the expansion rides the transition and
        // reads mid-flight — the ceremony stands. The first step's draw
        // is the retarget frame (elapsed zero); the second samples it.
        let box_bounds = vcx.debug_bounds("harness-box").expect("the box draws");
        let click_at = gpui_kit::point(
            box_bounds.origin.x + px(f32::from(box_bounds.size.width) / 2.0),
            box_bounds.origin.y + px(f32::from(box_bounds.size.height) - 8.0),
        );
        vcx.simulate_click(click_at, Modifiers::default());
        step(vcx);
        step(vcx);
        let mid_flight = height(vcx, write);
        assert!(
            mid_flight > at_rest && mid_flight < 98.0,
            "the cursor's entering rides the transition: mid_flight={mid_flight}"
        );
        // Let it settle at the expanded rows' floor.
        for _ in 0..6 {
            step(vcx);
        }
        let at_floor = height(vcx, write);
        // The growth a keystroke brings past the floor: one frame and
        // it stands — no trailing window to flash in.
        type_into_box(vcx, &input, "one\ntwo\nthree\nfour\nfive");
        step(vcx);
        let stood = height(vcx, write);
        step(vcx);
        let stood_again = height(vcx, write);
        assert!(
            stood > at_floor,
            "the growth stands past the floor: at_floor={at_floor}, stood={stood}"
        );
        assert_eq!(
            stood, stood_again,
            "the growth stands at once: stood={stood}, stood_again={stood_again}"
        );
    }
}
