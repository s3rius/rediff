//! `rediff-desktop` — the GPUI desktop front-end for rediff.
//!
//! argv is parsed here, before GPUI takes over (GPUI never touches it):
//! an optional single folder argument opens that project directly (§6.1).
//! Without one, the app opens into its Recent view — unless the LLM
//! config is incomplete, in which case the startup gate holds it in
//! Settings until it validates (§3 #10).

mod app;
mod chunk_display;
mod comments;
mod config;
mod entity;
mod git;
mod recent;
mod screens;
mod settings;
mod ui;
mod views;
mod worker;

use std::{borrow::Cow, path::PathBuf};

use gpui_kit::{
    AppContext as _, AssetSource, SharedString, TaskExt as _, TitlebarOptions, WindowBounds,
    WindowOptions, px, size,
};

// The default component bundle carries every icon the components reach
// for; the sidebar's projects-list item wants the catalog's List icon,
// which the bundle does not include. `with_assets` takes a single source,
// so the two compose here: the bundle answers first, the extra second.
gpui_kit::assets::icon_assets!(CatalogIcons, [List]);

/// The app's asset source: the default icon bundle plus the catalog icons
/// the app reaches for beyond it.
struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        match gpui_kit::assets::Assets::get(path) {
            Some(file) => Ok(Some(file.data)),
            None => CatalogIcons.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut paths = AssetSource::list(&gpui_kit::assets::Assets, path)?;
        paths.extend(CatalogIcons.list(path)?);
        Ok(paths)
    }
}

fn main() {
    // The optional folder argument (§6.1). Everything past the first is
    // ignored: one window, one project at a time.
    let folder_arg = std::env::args_os().nth(1).map(PathBuf::from);

    gpui_kit::application()
        // Assets are mandatory: without them the component icons render
        // blank (§4.3).
        .with_assets(AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);

            // §6.8: the basic keyboard set. Arrows/Enter inside the lists
            // are bound by the list component itself; `/` focuses the
            // branch search (only meaningful on the Project screen — the
            // handler checks), and Ctrl/Cmd+Q quits. The comment
            // composer's save key is bound by the review page (§6.4).
            cx.bind_keys([
                gpui_kit::KeyBinding::new("ctrl-q", app::Quit, None),
                gpui_kit::KeyBinding::new("cmd-q", app::Quit, None),
                gpui_kit::KeyBinding::new("/", app::FocusBranchSearch, None),
            ]);

            gpui_kit::open_window(
                // 1280×720, 16:9 (§3 #1).
                WindowOptions {
                    window_bounds: Some(WindowBounds::centered(
                        None,
                        size(px(1280.), px(720.)),
                        cx,
                    )),
                    titlebar: Some(TitlebarOptions {
                        // `Rediff {repo folder name}` once a project is
                        // open; the view updates it.
                        title: Some("Rediff".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    let root = cx.new(|cx| app::RediffApp::new(folder_arg.clone(), window, cx));
                    // The weak handle lets every callback that outlives a
                    // render reach the root view — and propagates to the
                    // screens built alongside it.
                    root.update(cx, |app, cx| app.set_weak(root.downgrade(), cx));
                    // Theme: follow the system appearance unless Settings
                    // pins an explicit one; re-sync when it flips.
                    root.update(cx, |app, cx| app.watch_system_appearance(window, cx));
                    // Startup: the gate check and the argv folder open —
                    // after the weak handles are in place (§6.1).
                    root.update(cx, app::RediffApp::startup);
                    root
                },
            )
            .detach_and_log_err(cx);
        });
}
