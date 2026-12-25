//! The hover docs card: the card beside the mouse that the review
//! page's Ctrl/Cmd+hover raises, and everything it stands on — its
//! placement, its measurement, its keep-open reach, and the paint-side
//! layer that lowers it when the pointer leaves the reach.
//!
//! The card rides the root (its coordinate space is the window's, and
//! it anchors at the mouse), but the gesture that raises it is the
//! review screen's policy: this module owns the card's stand and the
//! rules around it, the screen owns when a hover dispatches and stands
//! down. The root renders the card as a deferred slot over every page;
//! the close it rides is wired by the root to the page on top, so this
//! module never names a screen.
//!
//! The items stand `pub` inside the private module — the module's own
//! privacy is the crate's bound.

use std::rc::Rc;

use gpui_kit::{
    AnyElement, App, AppContext, AvailableSpace, Bounds, ElementId, GlobalElementId,
    InspectorElementId, LayoutId, MouseExitEvent, MouseMoveEvent, Pixels, Point, Size, WeakEntity,
    Window,
    component::{ActiveTheme as _, scroll::ScrollableElement as _, text::TextView, v_flex},
    div,
    prelude::*,
    px, size,
};
use rediff_core::HoverDocs;

use crate::{app::RediffApp, entity};

/// The hover docs card: the docs to show, and the mouse's spot — in
/// window coordinates — where the card stands. The root renders the
/// card offset from that spot; the root spans the whole window, so the
/// coordinates place it true.
pub struct HoverCard {
    pub docs: HoverDocs,
    pub anchor: Point<Pixels>,
}

/// Raise the hover docs card at the mouse's spot — the review page's
/// hover watcher rides it, replacing whatever card stood. The root
/// renders the card; the page itself stays out of the way.
pub fn show(
    weak: Option<&WeakEntity<RediffApp>>,
    docs: HoverDocs,
    anchor: Point<Pixels>,
    cx: &mut impl AppContext,
) {
    entity::with_weak(weak, cx, |app, cx| {
        app.hover_card = Some(HoverCard { docs, anchor });
        cx.notify();
    });
}

/// Lower the hover docs card — the pointer left the text and the card's
/// reach, the modifier let go, or the review page went away. A card that
/// does not stand is no news.
pub fn clear(weak: Option<&WeakEntity<RediffApp>>, cx: &mut impl AppContext) {
    entity::with_weak(weak, cx, |app, cx| {
        if app.hover_card.take().is_some() {
            app.hover_card_size = None;
            app.hover_card_region = None;
            cx.notify();
        }
    });
}

/// Whether the standing card holds the pointer at `point`: inside the
/// card's keep-open region — the hold around the gesture's word, the
/// travel to the card as it stands, and the card itself. The review's
/// hover watcher asks before it stands anything down, and only where
/// no word stands under the pointer: a pointer over the card, in the
/// travel's gaps, or wandering near the word is reading, not
/// gesturing — but a word under the pointer is a gesture the reach
/// does not hold, wherever it stands.
pub fn holds(
    weak: Option<&WeakEntity<RediffApp>>,
    point: Point<Pixels>,
    cx: &mut impl AppContext,
) -> bool {
    entity::with_weak(weak, cx, |app, _| {
        app.hover_card_region
            .is_some_and(|region| region.contains(&point))
    })
    .unwrap_or(false)
}

/// The hover card's deferred priority: above everything the component
/// does not defer — the sheet layer among them — and below the dialogs
/// (deferred at 10 + their index) and the notifications (11 + their
/// count): a modal stroke outranks a transient hover hint.
pub const PRIORITY: usize = 9;

/// The offset the card stands at from the mouse: far enough that the
/// pointer never rests on the card unbidden — a card under the cursor
/// would steal the hover that raised it — close enough to read as
/// belonging to the symbol under the pointer. The pointer may travel
/// to the card all the same: the card's keep-open reach (see
/// [`holds`]) holds it once it does.
pub const OFFSET: Pixels = px(16.);
/// The card's width cap: hover docs are prose and signatures; longer
/// lines wrap rather than stretch across the window.
const MAX_WIDTH: Pixels = px(460.);
/// The breathing room the card keeps from the window's edges.
const EDGE: Pixels = px(8.);
/// The docs' height cap inside the card: a long answer scrolls within
/// the card instead of stretching it — the card stays a card, and every
/// line stays reachable by the pointer.
const BODY_MAX_HEIGHT: Pixels = px(360.);
/// The reach around the card's keep-open region: the slop that lets a
/// pointer travel to the card and settle inside it without the edges
/// of the reach deciding the card's fate on their own.
const REACH: Pixels = px(16.);
/// The hold around the word the gesture raised the card for: the
/// pointer may leave the word in any direction and keep reading — the
/// card stands while the pointer wanders near the symbol it was raised
/// for, and only a trip beyond the hold, a word of its own under the
/// pointer, or the reach's own edges lower it.
const HOLD: Pixels = px(64.);

/// The hover docs card: the docs beside the mouse, popover-washed like
/// the copy bubble, stood next to the pointer and clamped inside the
/// window so a hover near an edge still shows the answer. The render
/// pairs it with its keep-open region — the reach that holds it while
/// the pointer travels from the word to it and rests inside ([`holds`]).
pub fn element(
    card: &HoverCard,
    size_cache: &mut Option<Size<Pixels>>,
    window: &mut Window,
    cx: &mut Context<RediffApp>,
) -> (AnyElement, Bounds<Pixels>) {
    let bounds = window.bounds().size;
    // The card's stand as it measures, taken once per raise: the docs
    // stand still while the card does, so the first render's
    // measurement serves every redraw after it. Measured before the
    // stand is computed — the clamp holds the card as it is, not as
    // the widest and tallest answer it could have been.
    let size = if let Some(size) = size_cache {
        *size
    } else {
        let size = measure(&card.docs, window, cx);
        *size_cache = Some(size);
        size
    };
    // The card stands beside the mouse: below-right of it by default,
    // flipped to the opposite side when that side has no room and the
    // other does — the card stays next to the word the gesture raised
    // it for rather than covering it, and clamps to the edge when it
    // fits nowhere.
    let left = stand(card.anchor.x, size.width, bounds.width);
    let top = stand(card.anchor.y, size.height, bounds.height);
    let region = keep_open_region(card.anchor, Point::new(left, top), size);
    let element = div()
        .debug_selector(|| "hover-card".to_owned())
        .absolute()
        .left(left)
        .top(top)
        .max_w(MAX_WIDTH)
        // The card shields what stands behind it: the diff's scroll and
        // hover listeners gate on their hitbox entering the hit test,
        // and an occluding hitbox ends that walk. The wheel over the
        // card therefore scrolls the card and never the diff beneath,
        // and the pointer resting here reads the docs instead of
        // gesturing at the text they cover.
        .occlude()
        .bg(cx.theme().popover)
        .text_color(cx.theme().popover_foreground)
        .border_1()
        .border_color(cx.theme().border)
        .rounded(cx.theme().radius)
        .p_3()
        .child(docs_body(&card.docs))
        .into_any_element();
    (element, region)
}

/// One axis's stand for the card: the spot beside the anchor on the
/// preferred side when the card fits there whole, the opposite side
/// when it does not fit here but fits there — the card stays next to
/// the word the gesture raised it for instead of covering it — and the
/// far edge clamped when it fits neither.
fn stand(anchor: Pixels, extent: Pixels, span: Pixels) -> Pixels {
    let preferred = anchor + OFFSET;
    if preferred + extent <= span - EDGE {
        return preferred;
    }
    let flipped = anchor - extent - OFFSET;
    if flipped >= EDGE {
        return flipped;
    }
    (span - extent - EDGE).max(EDGE)
}

/// The card's stand as it will measure: the docs laid out at the
/// card's width cap, wrapped and capped to the body's height, with the
/// wash of padding and border added around them. Two measuring passes,
/// once per raise — so the keep-open region holds the card as it
/// stands, not as it could.
fn measure(docs: &HoverDocs, window: &mut Window, cx: &mut App) -> Size<Pixels> {
    // The wash the card adds around the body: its padding and border.
    let wash = px(26.);
    let body_max_width = (MAX_WIDTH - wash).max(px(0.));
    // The body's natural width, unwrapped: the card shrinks to short
    // answers and wraps long ones at its cap.
    let width = docs_body(docs)
        .layout_as_root(
            size(AvailableSpace::MaxContent, AvailableSpace::MaxContent),
            window,
            cx,
        )
        .width
        .ceil()
        .max(px(1.))
        .min(body_max_width);
    // The body's height at that width — wrapped, capped by the scroll.
    let height = div()
        .w(width)
        .child(docs_body(docs))
        .into_any_element()
        .layout_as_root(
            size(AvailableSpace::Definite(width), AvailableSpace::MaxContent),
            window,
            cx,
        )
        .height
        .min(BODY_MAX_HEIGHT);
    Size::new(width + wash, height + wash)
}

/// The card's keep-open region: the hold around the gesture's word —
/// the pointer leaving it in any direction stays held near the
/// symbol — unioned with the travel to the card as it stands and the
/// card itself, and the reach of slop around them all. The pointer
/// anywhere inside holds the card up; outside it, the word rules take
/// over again.
fn keep_open_region(
    anchor: Point<Pixels>,
    origin: Point<Pixels>,
    size: Size<Pixels>,
) -> Bounds<Pixels> {
    let word = Bounds::new(
        Point::new(anchor.x - HOLD, anchor.y - HOLD),
        Size::new(HOLD * 2., HOLD * 2.),
    );
    let card = Bounds::new(origin, size);
    let region = word.union(&card);
    Bounds::new(
        Point::new(region.origin.x - REACH, region.origin.y - REACH),
        Size::new(
            region.size.width + REACH * 2.,
            region.size.height + REACH * 2.,
        ),
    )
}

/// The card's paint-side companion. The card rides the root's deferred
/// layer, but the diff's hover watcher hears only when the pointer's
/// word or the modifiers change — a pointer that leaves the card's
/// reach over bare text would leave the card standing on nothing. The
/// layer registers window-level listeners for the frame it paints in:
/// the pointer outside the reach, or out of the window altogether,
/// stands the gesture down — the way the reach holds it while the
/// pointer travels in.
///
/// The close rides as a callback the root wires when it renders the
/// slot — the stand-down of the page that raised the card, or the
/// card's own lowering once that page is gone — so this layer never
/// names a screen.
pub struct HoverCardLayer {
    pub element: AnyElement,
    pub region: Bounds<Pixels>,
    /// The close: the gesture's stand-down while its screen lives, the
    /// card's own lowering once it does not. The root builds it from
    /// the page on top when it renders the slot.
    pub close: Rc<dyn Fn(&mut App)>,
}

impl Element for HoverCardLayer {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let layout_id = self.element.request_layout(window, cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.element.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.element.paint(window, cx);
        let region = self.region;
        // The pointer outside the reach has left the gesture: the card
        // stands down with it. The word rules wait until it returns.
        let close = self.close.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
            if phase.bubble() && !region.contains(&event.position) {
                close(cx);
            }
        });
        // So does the pointer leaving the window — no move inside it
        // follows, and the card would stand on nothing.
        let close = self.close.clone();
        window.on_mouse_event(move |_event: &MouseExitEvent, _phase, _, cx| {
            close(cx);
        });
    }
}

/// The docs inside the card, in a scroll that owns the wheel: a long
/// answer scrolls within the card instead of stretching it — every
/// line stays reachable by the pointer — and a scroll that fits stays
/// put rather than driving the diff beneath. A markdown answer rides
/// the rich text view: headings stand over the prose, emphasis and
/// inline code render as written, fenced blocks take the app's syntax
/// highlighter, and lists keep their markers — the installed component
/// defaults wash the view in the surface's text color. A plain answer
/// stands verbatim, line for line: its asterisks are the author's, not
/// markup.
fn docs_body(docs: &HoverDocs) -> AnyElement {
    let body = if docs.markdown {
        TextView::markdown("hover-docs", docs.text.as_str())
            .selectable(false)
            .text_sm()
            .into_any_element()
    } else {
        v_flex()
            .gap_1()
            .children(
                docs.text
                    .lines()
                    .map(|line| div().text_sm().child(line.to_owned())),
            )
            .into_any_element()
    };
    div()
        .debug_selector(|| "hover-body-scroll".to_owned())
        .max_h(BODY_MAX_HEIGHT)
        .overflow_y_scrollbar()
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .child(body)
        .into_any_element()
}
