//! The review page's Options menu: Tests filter / View mode / wrap,
//! built on gpui-component's dropdown menu anchored to its button.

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
    entity,
    screens::review::ReviewScreen,
    settings::{DiffModePref, TestsFilter},
};

// ----------------------------------------------------------------------
// The review page's Options menu
// ----------------------------------------------------------------------

/// The diff view page's Options menu: the **Tests** filter over the
/// review stack (With / Without / Only), the **View** mode (Unified /
/// Split / Dynamic), and **wrap** — the boolean line-wrapping flag.
/// Every choice is written to the global UI settings, so all diff views
/// use it — this one included, and every one opened afterwards.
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
                .item(view_item(
                    "Dynamic",
                    DiffModePref::Dynamic,
                    view == DiffModePref::Dynamic,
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
/// persists the choice globally and applies it to this review. Dynamic
/// resolves against the chunk's files as they stand — the style lands
/// on the spot, not on the next chunk.
fn view_item(
    label: &'static str,
    mode: DiffModePref,
    checked: bool,
    review: WeakEntity<ReviewScreen>,
) -> PopupMenuItem {
    PopupMenuItem::new(label)
        .checked(checked)
        .on_click(move |_, _, cx| {
            entity::with_weak(Some(&review), cx, |screen, cx| {
                entity::with_weak(screen.weak.as_ref(), cx, |root, cx| {
                    root.settings.update(cx, |settings, cx| {
                        settings.set_diff_mode(mode, cx);
                    });
                });
                let diff_mode = match mode {
                    DiffModePref::Unified => DiffMode::Unified,
                    DiffModePref::Split => DiffMode::Split,
                    DiffModePref::Dynamic => screen.dynamic_diff_mode(cx),
                };
                screen.apply_diff_mode(diff_mode, cx);
            });
        })
}
