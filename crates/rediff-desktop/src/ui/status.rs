//! The status pieces every screen stands its waits and gaps on: the
//! centered column the loading and failure states ride in, the spinner
//! pane and line that stand a fetch's wait, the quiet line where a
//! list has nothing to show, and the empty state that explains a gap.

use gpui_kit::{
    AnyElement, App,
    component::{
        ActiveTheme as _, Sizable as _, Size,
        empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle},
        h_flex,
        spinner::Spinner,
        v_flex,
    },
    div,
    prelude::*,
};

/// The centered column the loading and failure states ride in: the
/// pane's whole area, its content centered, the pieces spaced apart.
pub fn centered() -> gpui_kit::Div {
    v_flex().size_full().items_center().justify_center().gap_3()
}

/// A loading pane: the spinner over a muted line, centered in the area
/// that stands it — the pane's whole wait, nothing else.
pub fn loading_pane(text: impl Into<String>, cx: &App) -> AnyElement {
    let text = text.into();
    centered()
        .child(Spinner::new())
        .child(div().text_color(cx.theme().muted_foreground).child(text))
        .into_any_element()
}

/// A loading line: the fetch's spinner over its words, standing in a
/// list's place while no answer stands up.
pub fn loading_line(text: impl Into<String>, cx: &App) -> gpui_kit::Div {
    let text = text.into();
    h_flex()
        .gap_2()
        .items_center()
        .px_3()
        .py_2()
        .child(Spinner::new().with_size(Size::Small))
        .child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(text),
        )
}

/// The quiet line: where a list has nothing to show, a muted line
/// stands in its place — no checks yet, no reviews yet, no comments
/// yet. The line fills the list's room so the list below never jumps.
pub fn quiet_line(text: impl Into<String>, cx: &App) -> gpui_kit::Div {
    let text = text.into();
    div().flex_1().min_h_0().px_3().py_2().child(
        div()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(text),
    )
}

/// A centered empty state: a title over a description — the gap the
/// screen carries, spelled out.
pub fn empty_state(
    title: impl Into<gpui_kit::SharedString>,
    description: impl Into<gpui_kit::SharedString>,
) -> Empty {
    let title = title.into();
    let description = description.into();
    Empty::new().header(
        EmptyHeader::new()
            .title(EmptyTitle::new().child(title))
            .description(EmptyDescription::new().child(description)),
    )
}
