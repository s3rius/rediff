//! The three-dot menu (§6.5): one button, top-left, on **every** screen —
//! Open… / Settings / About / Quit. Built on gpui-component's dropdown
//! menu anchored to the button.

use gpui_kit::{
    IntoElement, WeakEntity,
    component::{
        IconName,
        button::{Button, ButtonVariants as _},
        menu::{DropdownMenu as _, PopupMenuItem},
    },
};

use crate::{app::RediffApp, entity};

/// The menu button. `app` drives Open… and Settings; About and Quit need
/// no app state (the dialog is static, quitting is platform-level).
pub fn menu_button(app: &WeakEntity<RediffApp>) -> impl IntoElement {
    let app = app.clone();
    Button::new("main-menu")
        .ghost()
        .icon(IconName::EllipsisVertical)
        .accessibility_label("Main menu")
        .tooltip("Menu")
        .dropdown_menu(move |menu, _window, _cx| {
            // Each item's click handler outlives the builder call on its
            // own — every one gets a handle of its own.
            let app_open = app.clone();
            let app_settings = app.clone();
            menu.item(
                PopupMenuItem::new("Open…")
                    .icon(IconName::FolderOpen)
                    .on_click(move |_, _, cx| {
                        RediffApp::open_folder_dialog(&app_open, cx);
                    }),
            )
            .item(
                PopupMenuItem::new("Settings")
                    .icon(IconName::Settings)
                    .on_click(move |_, _, cx| {
                        entity::with_weak(
                            Some(&app_settings),
                            cx,
                            super::super::app::RediffApp::goto_settings,
                        );
                    }),
            )
            .item(
                PopupMenuItem::new("About")
                    .icon(IconName::Info)
                    .on_click(|_, window, cx| crate::ui::about::show(window, cx)),
            )
            .item(PopupMenuItem::separator())
            .item(PopupMenuItem::new("Quit").on_click(|_, _window, cx| {
                cx.quit();
            }))
        })
}