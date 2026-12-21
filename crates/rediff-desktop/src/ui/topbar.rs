//! The topbar: the window's header row, rendered by the root above the
//! sidebar and the content on every screen but Settings. Its search bar
//! takes 45% of the bar's width and is the current screen's own search
//! input — the same `InputState` the screen filters with, so typing here
//! filters there and `/` focuses it. Settings has no search of its own,
//! so the root never hands this module an input while it shows.

use gpui_kit::{
    App, Entity, FontWeight, IntoElement,
    component::{ActiveTheme as _, IconName, h_flex, input::Input},
    div,
    prelude::*,
    relative,
};

/// The bar: brand on the left, the search bar centered, the `/` focus
/// hint on the right. The search carries 45% of the bar's width —
/// `flex_basis` against the bar, growing never, shrinking only when the
/// bar is too narrow for its neighbours — and equal flex zones on
/// either side split the rest, which is what keeps it centered.
// `use<>`: the element clones the input state into itself, so it
// captures neither parameter's lifetime (Rust 2024's impl-Trait
// capture rules would otherwise keep the borrow alive).
pub fn render(
    search: &Entity<gpui_kit::component::input::InputState>,
    cx: &App,
) -> impl IntoElement + use<> {
    let muted = cx.theme().muted_foreground;
    h_flex()
        .flex_none()
        .h_12()
        .items_center()
        .gap_4()
        .px_4()
        .border_b_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().background)
        .child(
            h_flex().flex_1().min_w_0().child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::MEDIUM)
                    .child("Rediff"),
            ),
        )
        .child(
            div()
                .flex_basis(relative(0.45))
                .flex_grow_0()
                .flex_shrink_1()
                .min_w_0()
                .child(Input::new(search).cleanable(true).prefix(IconName::Search)),
        )
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .justify_end()
                .child(div().flex_none().text_sm().text_color(muted).child("/")),
        )
}
