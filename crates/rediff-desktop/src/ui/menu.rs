//! The three-dot menu (§6.5): one button, top-left, on **every** screen —
//! Open… / Settings / About / Quit. Built on gpui-component's dropdown
//! menu anchored to the button. Also here: the review page's Options menu
//! (Tests filter / View mode / wrap).

use gpui_kit::{
    IntoElement, WeakEntity,
    component::{
        IconName,
        button::{Button, ButtonVariants as _},
        diff::DiffMode,
        menu::{DropdownMenu as _, PopupMenuItem},
    },
};

use crate::{
    app::RediffApp,
    entity,
    screens::review::ReviewScreen,
    settings::{DiffModePref, TestsFilter},
};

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

// ----------------------------------------------------------------------
// The review page's Options menu
// ----------------------------------------------------------------------

/// The diff view page's Options menu: the **Tests** filter over the
/// review stack (With / Without / Only), the **View** mode (Unified /
/// Split), and **wrap** — the boolean line-wrapping flag. Every choice
/// is written to the global UI settings, so all diff views use it — this
/// one included, and every one opened afterwards.
///
/// The snapshot arguments (`tests`, `view`, `wrap`) drive the checkmarks:
/// the caller reads them from the settings right before building, and the
/// menu rebuilds on every open.
pub fn options_menu(
    review: &WeakEntity<ReviewScreen>,
    tests: TestsFilter,
    view: DiffModePref,
    wrap: bool,
) -> impl IntoElement {
    // Each menu level's builder and click handlers outlive the builder
    // call on their own — every one gets an owned clone of its own.
    let review = review.clone();
    Button::new("options-menu")
        .ghost()
        .icon(IconName::Settings2)
        .accessibility_label("Options")
        .tooltip("Options")
        .dropdown_menu(move |menu, window, cx| {
            let review_tests = review.clone();
            let review_view = review.clone();
            let review_wrap = review.clone();
            menu.submenu("Tests", window, cx, move |menu, _window, _cx| {
                menu.item(test_item(
                    "With",
                    TestsFilter::With,
                    tests == TestsFilter::With,
                    review_tests.clone(),
                ))
                .item(test_item(
                    "Without",
                    TestsFilter::Without,
                    tests == TestsFilter::Without,
                    review_tests.clone(),
                ))
                .item(test_item(
                    "Only",
                    TestsFilter::Only,
                    tests == TestsFilter::Only,
                    review_tests.clone(),
                ))
            })
            .submenu("View", window, cx, move |menu, _window, _cx| {
                menu.item(view_item(
                    "Unified",
                    DiffModePref::Unified,
                    view == DiffModePref::Unified,
                    review_view.clone(),
                ))
                .item(view_item(
                    "Split",
                    DiffModePref::Split,
                    view == DiffModePref::Split,
                    review_view.clone(),
                ))
            })
            .item(PopupMenuItem::separator())
            .item(
                PopupMenuItem::new("Wrap")
                    .checked(wrap)
                    .on_click(move |_, _, cx| {
                        entity::with_weak(Some(&review_wrap), cx, |screen, cx| {
                            entity::with_weak(screen.weak.as_ref(), cx, |root, cx| {
                                let target = !root.settings.read(cx).ui.wrap;
                                root.settings.update(cx, |settings, cx| {
                                    settings.set_wrap(target, cx);
                                });
                            });
                            // The diff element reads the flag when it renders.
                            cx.notify();
                        });
                    }),
            )
        })
}

/// One Tests-filter row: checked when it is the active filter; clicking
/// persists the choice globally and applies it to this review.
fn test_item(
    label: &'static str,
    filter: TestsFilter,
    checked: bool,
    review: WeakEntity<ReviewScreen>,
) -> PopupMenuItem {
    PopupMenuItem::new(label)
        .checked(checked)
        .on_click(move |_, _, cx| {
            entity::with_weak(Some(&review), cx, |screen, cx| {
                entity::with_weak(screen.weak.as_ref(), cx, |root, cx| {
                    root.settings.update(cx, |settings, cx| {
                        settings.set_tests_filter(filter, cx);
                    });
                });
                // The global setting changed; this review applies it now.
                screen.apply_tests_filter(cx);
            });
        })
}

/// One View-mode row: checked when it is the active mode; clicking
/// persists the choice globally and applies it to this review.
fn view_item(
    label: &'static str,
    mode: DiffModePref,
    checked: bool,
    review: WeakEntity<ReviewScreen>,
) -> PopupMenuItem {
    let diff_mode = match mode {
        DiffModePref::Unified => DiffMode::Unified,
        DiffModePref::Split => DiffMode::Split,
    };
    PopupMenuItem::new(label)
        .checked(checked)
        .on_click(move |_, _, cx| {
            entity::with_weak(Some(&review), cx, |screen, cx| {
                entity::with_weak(screen.weak.as_ref(), cx, |root, cx| {
                    root.settings.update(cx, |settings, cx| {
                        settings.set_diff_mode(mode, cx);
                    });
                });
                screen.apply_diff_mode(diff_mode, cx);
            });
        })
}
