//! The sheet module: the review's four sheets — peek, review, checks,
//! overview — ride the window's sheet layer with one stand, and this
//! module owns it. The layer keeps a single top: an opener that would stand a new
//! sheet lowers whatever stands first ([`close_active`]). The builder
//! scaffold ([`scaffold`]) owns the rest of the discipline — the sheet
//! at its fraction of the window, and the view-entity liveness: the
//! view stands up once before the open (a view built inside the builder
//! itself lands outside the sheet's hit tree — the builder runs per
//! paint pass, and each fresh entity draws without a hitbox of its
//! own), and every paint pass hands the sheet its own handle to that
//! one view.
//!
//! Each sheet contributes its content — its title, its body, its close
//! unwind — through the scaffold; the sizing decision (the fraction)
//! rides with the sheet, the mechanics ride here. The peek sheet keeps
//! its stack policy — the peek stack, the unwind's pop-and-reopen — on
//! top of the module's stand.
//!
//! The items stand `pub(super)` — the review module's bound.

use gpui_kit::{App, DefiniteLength, Window, component::WindowExt as _, component::sheet::Sheet};

/// Lower the standing sheet, if one stands — the sheet layer keeps a
/// single top, so an opener that would stand a new sheet lowers
/// whatever stands first: a sheet already standing gives its place.
pub(super) fn close_active(window: &mut Window, cx: &mut App) {
    if window.has_active_sheet(cx) {
        window.close_sheet(cx);
    }
}

/// The builder scaffold every review sheet rides: the sheet at its
/// fraction of the window, the content's word ruling the rest — the
/// title, the body, the close unwind. The builder rides `Fn`: every
/// paint pass hands the sheet its own handle to the content's one
/// entities — the liveness discipline the module's doc names.
pub(super) fn scaffold(
    fraction: f32,
    content: impl Fn(Sheet, &mut Window, &mut App) -> Sheet + 'static,
) -> impl Fn(Sheet, &mut Window, &mut App) -> Sheet + 'static {
    Box::new(move |sheet: Sheet, window: &mut Window, cx: &mut App| {
        content(sheet.size(DefiniteLength::Fraction(fraction)), window, cx)
    })
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, IntoElement, Render, Window, component::WindowExt, div};

    use super::*;

    /// A renderable shell: the sheet layer rides the window, and the
    /// window needs a view to stand on.
    struct Shell;

    impl Render for Shell {
        fn render(&mut self, _: &mut Window, _: &mut gpui_kit::Context<Self>) -> impl IntoElement {
            div()
        }
    }

    /// The stand the module owns: a sheet opened through the scaffold
    /// stands, [`close_active`] lowers it, and lowering again — nothing
    /// standing — is no news.
    #[gpui_kit::test]
    fn the_scaffold_stands_and_close_lowers(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (_, cx) = cx.add_window_view(|window, cx| {
            let shell = cx.new(|_| Shell);
            gpui_kit::base::Root::new(shell, window, cx)
        });
        // The scaffold's sheet stands.
        cx.update(|window, cx| {
            window.open_sheet(cx, scaffold(0.4, |sheet, _, _| sheet));
        });
        let stands = cx.update(WindowExt::has_active_sheet);
        assert!(stands, "the scaffold's sheet stands");
        // The close lowers it.
        cx.update(close_active);
        let stands = cx.update(WindowExt::has_active_sheet);
        assert!(!stands, "close_active lowered the standing sheet");
        // Lowering again — nothing standing — is no news.
        cx.update(close_active);
        let stands = cx.update(WindowExt::has_active_sheet);
        assert!(!stands, "a second close stands quiet — nothing to lower");
    }
}
