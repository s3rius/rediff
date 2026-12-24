//! The author's face at discussion scale: the avatar image when there
//! is one, the author's initial standing in while it loads and if it
//! fails. Every surface that names a comment's or a review's author
//! rides it alike — the diff's cards, the sidebar's lists, the review
//! sheet's messages.

use gpui_kit::{App, IntoElement, component::ActiveTheme as _, div, prelude::*};

/// The face: the avatar image at `avatar_url` when one stands, or the
/// author's initial alone in a muted disc. The initial is the author's
/// first character, upper-cased — a `?` stands in for a name that
/// carries none.
pub fn comment_avatar(avatar_url: Option<&str>, author: &str, cx: &App) -> gpui_kit::AnyElement {
    let size = gpui_kit::px(16.);
    let muted = cx.theme().muted_foreground;
    let initial = author
        .chars()
        .next()
        .map_or('?', |c| c.to_uppercase().next().unwrap_or(c))
        .to_string();
    let disc = move || {
        // The closure stands as `Fn` — the fallback may be drawn more
        // than once — so the initial is cloned per draw, never moved.
        let initial = initial.clone();
        div()
            .w(size)
            .h(size)
            .rounded_full()
            .bg(muted.alpha(0.25))
            .flex()
            .items_center()
            .justify_center()
            .flex_none()
            .child(div().text_xs().text_color(muted).child(initial))
            .into_any_element()
    };
    match avatar_url {
        Some(url) => div()
            .w(size)
            .h(size)
            .rounded_full()
            .overflow_hidden()
            .flex_none()
            .child(
                gpui_kit::img(url)
                    .w_full()
                    .h_full()
                    .object_fit(gpui_kit::ObjectFit::Cover)
                    .with_fallback(disc),
            )
            .into_any_element(),
        None => disc(),
    }
}
