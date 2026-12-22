//! Unified notifications: every failure surfaces as a dismissible,
//! copyable, sticky toast; hints and confirmations as plain auto-dismissing
//! ones — no modals, and the app never navigates away because of an error.

use gpui_kit::{
    ClipboardItem,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
        notification::Notification,
    },
};

/// A plain info toast: no actions, so it auto-dismisses — the right
/// shape for a hint. The error builder below stays sticky on purpose;
/// hints should not pile up.
pub fn info(message: impl Into<String>) -> Notification {
    Notification::info(message.into())
}

/// A plain success toast: the same auto-dismissing shape as `info`,
/// for confirmations like "N comments copied".
pub fn success(message: impl Into<String>) -> Notification {
    Notification::success(message.into())
}

/// An update-available notification: the news stands until dismissed
/// (the action turns autohide off — an available update must not
/// evaporate mid-read), with the release page one click away. The
/// install itself lives on the About page; the toast's job is to be
/// seen, not to act.
pub fn update_available(latest: &str, release_url: &str) -> Notification {
    let message = format!(
        "rediff {latest} is available — you are running {}. \
         Install it from Settings → About.",
        crate::update::current_version()
    );
    let url = release_url.to_owned();
    Notification::info(message).action(move |_notification, _window, _cx| {
        // The action builder runs per render — the click handler gets
        // its own copy of the URL to open.
        let url = url.clone();
        Button::new("view-release")
            .small()
            .ghost()
            .label("View release")
            .on_click(move |_, _, _| {
                crate::github_auth::open_browser(&url);
            })
    })
}

/// An error notification carrying a **Copy** action: the full text goes to
/// the clipboard, and the toast stays until dismissed (setting an action
/// turns autohide off — a long git stderr must not evaporate mid-read).
pub fn error(message: impl Into<String>) -> Notification {
    let text = message.into();
    let clipboard = text.clone();
    Notification::error(text).action(move |_notification, _window, cx| {
        let weak = cx.entity().downgrade();
        // The action builder runs per render — the click handler gets its
        // own copy of the text to put on the clipboard.
        let clipboard = clipboard.clone();
        Button::new("copy-error")
            .small()
            .ghost()
            .label("Copy")
            .on_click(move |_, window, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(clipboard.clone()));
                if let Some(notification) = weak.upgrade() {
                    notification.update(cx, |notification, cx| notification.dismiss(window, cx));
                }
            })
    })
}
