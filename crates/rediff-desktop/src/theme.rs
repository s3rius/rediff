//! The theme policy: an explicit Settings choice wins; with none, the app
//! follows the system appearance. The Linux wayland backend reads the
//! color scheme via xdg-desktop-portal and fires the window's appearance
//! observers whenever it flips — the root registers one (see
//! [`RediffApp::watch_system_appearance`](crate::app::RediffApp::watch_system_appearance))
//! and routes flips back through [`apply`].

use gpui_kit::{Window, component::Theme, component::ThemeMode, component::theme::ThemeRegistry};

/// Apply the policy: a pinned theme is swapped into its mode's slot and
/// the mode switched; `None` follows the system appearance. Both paths
/// end with the row-contrast boost.
pub fn apply(pinned: Option<&str>, window: &mut Window, cx: &mut gpui_kit::App) {
    match pinned {
        Some(name) => apply_named(name, cx),
        None => follow_system(window, cx),
    }
}

/// Follow the system appearance: sync the theme to it and boost the
/// active-row contrast.
pub fn follow_system(window: &mut Window, cx: &mut gpui_kit::App) {
    Theme::sync_system_appearance(Some(window), cx);
    boost_active_row_contrast(cx);
}

/// Apply a registered theme by name: swap it into its mode's slot and
/// switch mode — the registry lookup and the swap are the whole
/// mechanism. An unknown name is ignored: the current theme stands.
pub fn apply_named(name: &str, cx: &mut gpui_kit::App) {
    let Some(theme) = ThemeRegistry::global(cx).themes().get(name).cloned() else {
        tracing::warn!("the theme `{name}` is not in the registry — ignoring it");
        return;
    };
    {
        let current = Theme::global_mut(cx);
        if theme.mode.is_dark() {
            current.dark_theme = theme.clone();
        } else {
            current.light_theme = theme.clone();
        }
    }
    let mode = if theme.mode.is_dark() {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };
    Theme::change(mode, None, cx);
    boost_active_row_contrast(cx);
}

/// Whether `name` is a theme the registry actually carries — a saved
/// name that no longer exists is stale, and the policy falls back to the
/// system rather than rendering an unknown theme.
pub fn is_registered(name: &str, cx: &gpui_kit::App) -> bool {
    ThemeRegistry::global(cx).themes().contains_key(name)
}

/// The stock theme tints the selected list row so faintly (~20% opaque)
/// it barely reads against the background; raise the opacity so the
/// chunk under review is obviously the active one. `Theme::update` keeps
/// colors, tokens, and the Base projection in step and refreshes every
/// window.
pub fn boost_active_row_contrast(cx: &mut gpui_kit::App) {
    Theme::update(cx, |theme| {
        theme.list_active.a = 0.6;
    });
}
