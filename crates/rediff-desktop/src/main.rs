//! `rediff-desktop` — the GPUI desktop front-end for rediff.
//!
//! argv is parsed here, before GPUI takes over (GPUI never touches it):
//! an optional single folder argument opens that project directly.
//! Without one, the app opens into its Recent view — unless the LLM
//! config is incomplete, in which case the startup gate holds it in
//! Settings until it validates.

mod activity;
mod app;
mod autodownload;
mod cache;
#[cfg(test)]
mod chunk_display;
mod comments;
mod config;
mod dispatch;
mod entity;
mod github_auth;
mod highlight;
mod hover_card;
mod http_client;
mod recent;
mod root_guard;
mod screens;
mod settings;
#[cfg(test)]
mod testutil;
mod theme;
mod ui;
mod update;
mod watcher;
mod worker;

use std::{borrow::Cow, path::PathBuf};

use gpui_kit::{
    AppContext as _, AssetSource, SharedString, TaskExt as _, TitlebarOptions, WindowBounds,
    WindowOptions,
    component::input::{Enter, MoveDown, MoveUp},
    px, size,
};

// The default component bundle carries every icon the components reach
// for; the app reaches beyond it: the sidebar's projects-list item
// wants the catalog's List, the command palette the PackagePlus,
// FolderPlus, and Git's trio, the pull-request section's merge and
// close buttons the GitMerge and GitPullRequestClosed, the review
// section's Comment button the MessageSquareText, the review sheet's
// jump arrow the ArrowUpRight, the checks sheet's download button the
// Download, and the sidebar's Checks section the status icons — Clock,
// X, Circle, CircleDot, and CircleMinus — none of them in the bundle,
// and each left out of this list drawing blank. `with_assets` takes a
// single source, so the two compose here: the bundle answers first, the
// extra second.
gpui_kit::assets::icon_assets!(
    CatalogIcons,
    [
        List,
        PackagePlus,
        ArrowUpRight,
        FolderPlus,
        GitPullRequest,
        GitBranch,
        GitFork,
        GitMerge,
        GitPullRequestClosed,
        MessageSquareText,
        Clock,
        X,
        Circle,
        CircleDot,
        CircleMinus,
        Download
    ]
);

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
    init_logging();

    // The caches are per-repository now: the old single files — every
    // project's splits in one, every repository's pull requests in one
    // — would stand beside the new layout forever. Remove them.
    cache::splits::remove_legacy();
    cache::pr::remove_legacy();

    // The GitHub answer cache persists across restarts: the store
    // directory's own file carries the last session's ETags and
    // bodies, so a restart's first reads ride conditional asks instead
    // of fetching every URL whole. Best-effort throughout — the file
    // is a cache, never a requirement.
    rediff_core::github::set_answer_cache_file(
        recent::store_dir().map(|dir| dir.join("etag_answers.json")),
    );

    // An in-place update parks its predecessor beside the running app
    // — the Windows exe's `.old`, the macOS bundle's `.old` sibling —
    // until the next start, when nothing holds them any more.
    update::cleanup_stale_replacements();

    // The optional folder argument. Everything past the first is ignored:
    // one window, one project at a time.
    let folder_arg = std::env::args_os().nth(1).map(PathBuf::from);

    gpui_kit::application()
        // Assets are mandatory: without them the component icons render
        // blank.
        .with_assets(AppAssets)
        // GPUI stands a null HTTP client by default — every remote
        // asset load fails against it, the comment avatars first — so
        // the app replaces it with the reqwest-backed one.
        .with_http_client(std::sync::Arc::new(http_client::ReqwestHttpClient::new()))
        .run(move |cx| {
            gpui_kit::init(cx);

            // The grammars the component library does not carry — Vue
            // and Terraform's HCL — register before any window exists,
            // so every highlighter built from here on resolves them.
            highlight::register();

            // The basic keyboard set. `/` focuses the topbar search of
            // whichever screen is on top (Settings has none), Ctrl/Cmd+P
            // raises the command palette, and Ctrl/Cmd+Q quits.
            // Arrows/Enter are bound globally so they
            // reach the root's list navigation with no input focused —
            // inside an input or a list, the component's own context
            // binding (caret, row selection) takes over instead. The
            // diff viewer adds its own on top: Ctrl/Cmd+F opens its find
            // bar, `n`/`p` jump between its changes — all handled
            // at the root, which knows which page is on top. Bare
            // characters (`/`, `n`, `p`) stay text inside an input: the
            // root's handlers let them propagate while a caret is in one.
            // The review page adds vim's step on top — `j`/`k` walk the
            // diff's chunks; the bare characters keep the same
            // stay-text discipline. ESC cancels a running split — bound
            // globally like the rest, but the root hands the stroke to
            // any focused input first. The comment composer's save key
            // is bound by the review page.
            cx.bind_keys([
                gpui_kit::KeyBinding::new("ctrl-q", app::Quit, None),
                gpui_kit::KeyBinding::new("cmd-q", app::Quit, None),
                gpui_kit::KeyBinding::new("/", app::FocusSearch, None),
                gpui_kit::KeyBinding::new("ctrl-p", app::OpenCommandPalette, None),
                gpui_kit::KeyBinding::new("cmd-p", app::OpenCommandPalette, None),
                gpui_kit::KeyBinding::new("down", MoveDown, None),
                gpui_kit::KeyBinding::new("up", MoveUp, None),
                gpui_kit::KeyBinding::new("j", screens::review::VimDown, None),
                gpui_kit::KeyBinding::new("k", screens::review::VimUp, None),
                gpui_kit::KeyBinding::new(
                    "enter",
                    Enter {
                        secondary: false,
                        shift: false,
                    },
                    None,
                ),
                gpui_kit::KeyBinding::new("ctrl-f", screens::review::FindInDiff, None),
                gpui_kit::KeyBinding::new("cmd-f", screens::review::FindInDiff, None),
                gpui_kit::KeyBinding::new("n", screens::review::NextChange, None),
                gpui_kit::KeyBinding::new("p", screens::review::PreviousChange, None),
                gpui_kit::KeyBinding::new("escape", screens::review::CancelSplit, None),
                // Ctrl/Cmd+C carries the window's text selection — the
                // check sheet's log lines stand as selectable text over
                // the window's selection layer. The root's handler does
                // the carrying; an empty selection propagates, the same
                // stay-out-of-the-way discipline as the bare characters.
                gpui_kit::KeyBinding::new("ctrl-c", gpui_kit::base::input::Copy, None),
                gpui_kit::KeyBinding::new("cmd-c", gpui_kit::base::input::Copy, None),
            ]);

            gpui_kit::open_window(
                // 1280×720, 16:9.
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
                    // One call finishes the bootstrap: the weak handles
                    // propagate to the pages, the theme policy applies,
                    // and the startup gate runs — all after the handles
                    // are in place.
                    let weak = root.downgrade();
                    root.update(cx, |app, cx| app.initialize(weak, window, cx));
                    root
                },
            )
            .detach_and_log_err(cx);
        });
}

/// Install the log subscriber: logs go to stderr. `RUST_LOG` selects the
/// filter; otherwise rediff's own diagnostics run at `info` while
/// third-party crates stay quiet at `warn` — the same shape the CLI
/// installs.
fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new("warn,rediff_desktop=info,rediff_core=info")
    });
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .init();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every icon the app draws beyond the component bundle stands in
    /// the asset source: a catalog icon left out of the list draws
    /// blank — the review sheet's jump arrow once did exactly that,
    /// the button clickable and the arrow invisible.
    #[test]
    fn the_asset_source_carries_every_icon_beyond_the_bundle() {
        for path in [
            "icons/list.svg",
            "icons/package-plus.svg",
            "icons/arrow-up-right.svg",
            "icons/folder-plus.svg",
            "icons/git-pull-request.svg",
            "icons/git-branch.svg",
            "icons/git-fork.svg",
            "icons/git-merge.svg",
            "icons/git-pull-request-closed.svg",
            "icons/message-square-text.svg",
            "icons/clock.svg",
            "icons/x.svg",
            "icons/circle.svg",
            "icons/circle-dot.svg",
            "icons/circle-minus.svg",
            "icons/download.svg",
        ] {
            let loaded = AppAssets.load(path).expect("the asset source answers");
            assert!(loaded.is_some(), "{path} stands in the asset source");
        }
    }
}
