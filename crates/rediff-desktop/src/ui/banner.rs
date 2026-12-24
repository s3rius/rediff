//! The warning banner: the strip that stands when something moved
//! under the reviewer — the repository changed since the split ran, or
//! changes stand outside the index the staged review reads. One shape
//! written once for every such strip: a faint wash of the warning
//! color over a hard border beneath it, the alert icon over the note,
//! and the escapes that ride at the strip's right.

use gpui_kit::{
    App,
    component::{ActiveTheme as _, Icon, IconName, h_flex},
    div,
    prelude::*,
};

/// The banner: the wash, the border beneath it, the alert icon, and
/// the note. The escapes ride it as children at its right — a banner
/// with nothing to do stands the note alone.
pub fn warning(text: impl Into<String>, cx: &App) -> gpui_kit::Div {
    let text = text.into();
    h_flex()
        .flex_none()
        .gap_2()
        .items_center()
        .px_3()
        .py_2()
        .border_b_1()
        .border_color(cx.theme().border)
        // A faint wash of the warning color: the strip reads as an
        // alert in both themes without shouting over the content.
        .bg(cx.theme().colors.warning.alpha(0.12))
        .child(
            Icon::new(IconName::TriangleAlert)
                .size_4()
                .text_color(cx.theme().warning),
        )
        .child(div().flex_1().text_sm().child(text))
}
