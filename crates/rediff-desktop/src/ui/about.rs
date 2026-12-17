//! The About dialog (§3 #17): a centered overlay — not a separate window.

use gpui_kit::{
    component::{
        Sizable as _, WindowExt as _, button::Button, v_flex,
    },
    div, prelude::*,
};

/// Open the About dialog over whatever screen is showing.
pub fn show(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) {
    window.open_dialog(cx, |dialog, _window, _cx| {
        dialog
            .title("Rediff desktop")
            .centered()
            .content(|content, _window, _cx| {
                content.child(
                    v_flex()
                        .gap_2()
                        .child(format!("Version {}", env!("CARGO_PKG_VERSION")))
                        .child(
                            div()
                                .text_sm()
                                .child("Code review, chunk by chunk — diffs split into LLM-grouped, readable reviews."),
                        ),
                )
            })
            .footer(
                Button::new("about-close")
                    .small()
                    .label("Close")
                    .on_click(|_, window, cx| {
                        window.close_dialog(cx);
                    }),
            )
    });
}