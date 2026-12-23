//! The theme policy: an explicit Settings choice wins; with none, the app
//! follows the system appearance. The Linux wayland backend reads the
//! color scheme via xdg-desktop-portal and fires the window's appearance
//! observers whenever it flips — the root registers one (see
//! [`RediffApp::watch_system_appearance`](crate::app::RediffApp::watch_system_appearance))
//! and routes flips back through [`apply`].

use gpui_kit::{Window, component::Theme, component::ThemeMode, component::theme::ThemeRegistry};

/// Apply the policy: a pinned theme is swapped into its mode's slot and
/// the mode switched; `None` follows the system appearance. Both paths
/// end with the row-contrast boost and the link accent.
pub fn apply(pinned: Option<&str>, window: &mut Window, cx: &mut gpui_kit::App) {
    match pinned {
        Some(name) => apply_named(name, cx),
        None => follow_system(window, cx),
    }
}

/// Follow the system appearance: sync the theme to it, boost the
/// active-row contrast, and lay the link accent over the result.
pub fn follow_system(window: &mut Window, cx: &mut gpui_kit::App) {
    Theme::sync_system_appearance(Some(window), cx);
    boost_active_row_contrast(cx);
    apply_link_accent(cx);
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
    apply_link_accent(cx);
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

/// The stock theme is grayscale: its `link` color sits at the text
/// color, so a link in the conversation paints in the body text and
/// reads as plain prose — only the pointer betrays it. A username
/// escapes this because the button's link variant carries a solid
/// underline of its own. Give links a color of their own — GitHub's
/// blue, lifted for the dark appearance so it holds against near-white
/// text — and they read as links everywhere: comments, the description,
/// anywhere the conversation renders Markdown. Runs beside the row
/// boost on every theme swap and appearance flip, so the accent
/// survives both.
#[allow(clippy::unreadable_literal)] // the literals are hex color codes
pub fn apply_link_accent(cx: &mut gpui_kit::App) {
    Theme::update(cx, |theme| {
        let (link, hover, active) = if theme.is_dark() {
            (0x58A6FF, 0x79C0FF, 0x318CEC)
        } else {
            (0x0969DA, 0x0860CA, 0x0550AE)
        };
        theme.link = accent(link);
        theme.link_hover = accent(hover);
        theme.link_active = accent(active);
    });
}

/// A hex triple as the theme's link color, opaque.
fn accent(hex: u32) -> gpui_kit::Hsla {
    gpui_kit::Hsla::from(gpui_kit::rgb(hex))
}

#[cfg(test)]
mod tests {
    /// The stock theme is grayscale — its link color sits at the text
    /// color, so a link paints as plain prose. The accent must pull links
    /// off that: after the policy runs, a link carries a color of its own
    /// (a saturated blue, not the achromatic gray of the text around it).
    // The test macro hands the context over as `&mut`; this test only
    // reads from it, hence the allow on the nursery's ref-mut lint.
    #[allow(clippy::needless_pass_by_ref_mut)]
    #[gpui_kit::test]
    fn the_link_accent_gives_links_a_color_of_their_own(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(super::apply_link_accent);
        let link = cx.update(|cx| {
            use gpui_kit::component::ActiveTheme as _;
            cx.theme().link
        });
        assert!(
            link.s > 0.3,
            "a link must carry an accent of its own, not the grayscale of the text — got {link:?}"
        );
    }
}
