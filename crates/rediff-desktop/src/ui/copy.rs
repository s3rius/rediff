//! The copy control: the ghost icon button that writes a string to the
//! clipboard at one click. gpui's labels are no more selectable than
//! this is willing to be, so the button is how the reviewer carries a
//! verification code, a comment's text, or a code block to their
//! paste.

use gpui_kit::{
    ClipboardItem, ElementId,
    component::{
        IconName, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
};

/// The copy button: `text` onto the clipboard at one click, the
/// tooltip spelling what rides. The accessibility label stands with
/// the tooltip — the button's name is its trade.
pub fn copy_button(id: impl Into<ElementId>, text: String, tooltip: &'static str) -> Button {
    Button::new(id)
        .ghost()
        .xsmall()
        .icon(IconName::Copy)
        .tooltip(tooltip)
        .accessibility_label(tooltip)
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        })
}
