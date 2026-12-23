//! The root view: navigation is a gpui-base [`NavStack`] of
//! self-rendering pages — the root owns the stack and mediates every
//! transition; the screens (`screens/`) own their state and behavior.
//! The window's chrome is a topbar across the top — brand, the current
//! page's search (45% of the bar, the `/` focus hint riding inside it)
//! — on every page (a page without a search, Settings, gets the bar
//! brand alone), and a vertical sidebar on the left — projects list,
//! current project, Settings — rendered on every page but the diff
//! viewer, which takes the whole window. Also here: the shared config and
//! the startup gate, the global UI settings every screen reads, the
//! notification hub, and the hand-off to the theme policy (`theme.rs`).

use std::{collections::VecDeque, path::PathBuf};

use gpui_kit::{
    AnyWindowHandle, App, AppContext, Context, Entity, FocusHandle, Focusable as _, Render,
    Subscription, WeakEntity, Window,
    assets::IconName,
    base::{NavMotion, NavStack, NavStackEvent, NavStackState},
    component::{
        ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, Size, WindowExt as _,
        command::{Command, CommandGroup, CommandItem, CommandState},
        h_flex,
        input::{Enter, Escape, MoveDown, MoveUp},
        notification::Notification,
        scroll::ScrollableElement as _,
        spinner::Spinner,
        status_bar::StatusBar,
        text::TextView,
        v_flex,
    },
    deferred, div,
    prelude::*,
    rems,
};

use futures::StreamExt as _;

use rediff_core::{
    HoverDocs,
    config::RediffConfig,
    github::{PullRequest, PullRequestUpdate, diff_pull_requests},
};

use crate::{
    config, entity, pr_cache, root_guard,
    screens::{
        project::{ProjectScreen, ProjectTab},
        recent::RecentScreen,
        review::{self, ReviewScreen},
        settings::SettingsScreen,
    },
    settings::{DiffModePref, TestsFilter, UiSettings},
    theme, ui, update,
    worker::{self, Outcome, WorkerHandle},
};

// App-level actions: quit, the topbar-search focus key, and the command
// palette's Ctrl/Cmd+P. The macro derives PartialEq on the unit-struct
// actions — Eq would be the honest companion, but the derive set is the
// macro's decision; the inner attribute silences the nursery lint
// against its expansion (an outer attribute on a macro invocation never
// reaches the generated items).
mod actions {
    #![allow(clippy::derive_partial_eq_without_eq)]
    gpui_kit::actions!(rediff, [Quit, FocusSearch, OpenCommandPalette]);
}
// Re-exported so `main.rs` can bind the keys.
pub use actions::{FocusSearch, OpenCommandPalette, Quit};

/// The status bar's entry keys: each ongoing activity owns one, and
/// the bar shows every entry that stands — the entries are what makes
/// the standing bar say something.
pub const BUSY_PULL_REQUESTS: &str = "pull-requests";
pub const BUSY_LSP_DOWNLOADS: &str = "lsp-downloads";
/// A pull request's discussion fetch in flight: the review page's
/// conversation rides it, from the open's fetch through the watcher's
/// refreshes.
pub const BUSY_DISCUSSION: &str = "discussion";
/// A pull request's reviews fetch in flight: the review page's reviews
/// pane and its header's verdict badge ride it, from the open's fetch
/// through the watcher's refreshes.
pub const BUSY_REVIEWS: &str = "reviews";
/// A conversation comment on its way to GitHub: the discussion pane's
/// post rides the worker from its click to its answer.
pub const BUSY_POST_COMMENT: &str = "comment-post";
/// A pull request's base branch on its way into the checkout: the
/// blocked pane's fetch rides the worker from its click to its answer.
pub const BUSY_BASE_FETCH: &str = "base-fetch";
/// A publish on its way to GitHub: the review verdict, its comments,
/// and the deletion queue ride the worker from the click to the answer.
pub const BUSY_PUBLISH: &str = "publish";
/// A review's split in flight: the dispatch's progress events stand on
/// the bar — the stages the worker reports, app-wide — from the
/// dispatch through the outcome.
pub const BUSY_SPLIT: &str = "split";
/// A project open in flight: the open's phases stand on the bar — from
/// the dispatch through the outcome — while the opening pane stands on
/// its own mood.
pub const BUSY_OPEN_PROJECT: &str = "open-project";
/// A stage-all (`git add -A`) in flight: the picker's strip rides the
/// worker from its click to its answer.
pub const BUSY_STAGE_ALL: &str = "stage-all";
/// A config save's rebuild in flight: the worker reconfigures the open
/// session's splitters from the save through the rebuild — a review
/// dispatched behind it waits on the worker's single thread, and the
/// bar says so.
pub const BUSY_RECONFIGURE: &str = "reconfigure";

const FUN_LINES: [&str; 11] = [
    "Rewriting your codebase in Rust ...",
    "Chatting with another LLM about your codebase. It doesn't like it so far ...",
    "Solving another Millennium problem before getting back to you ...",
    "Calling your HR dept to notify you about your backdoors ...",
    "Flipping some bits in your RAM so your code works ...",
    "Asking Dario's horse for advice ...",
    "Mining bitcoins before the review ...",
    "Don't forget to stay hydrated.",
    "Your code violated the LLMs' rules. Asking Chinese models instead ...",
    "Waking up an unpaid open-source developer to look at your diff ...",
    "Building another water-draining datacenter for the review ...",
];

/// A fun line's pick: time-seeded — a mood needs no randomness
/// dependency, and every load draws a different line.
pub fn fun_line() -> String {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as usize);
    FUN_LINES[seed % FUN_LINES.len()].to_owned()
}

/// How a notification reads: errors stick with a Copy action — a long git
/// stderr must not evaporate mid-read; hints and confirmations fade on
/// their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toast {
    Error,
    Info,
    Success,
}

/// The hover docs card the review page's Ctrl/Cmd+hover raises: the
/// docs to show, and the mouse's spot — in window coordinates — where
/// the card stands. The root renders the card offset from that spot;
/// the root spans the whole window, so the coordinates place it true.
pub struct HoverCard {
    pub docs: HoverDocs,
    pub anchor: gpui_kit::Point<gpui_kit::Pixels>,
}

/// What a command palette entry stands for: the navigation the
/// confirmed item runs. `Copy` — the confirm callback carries the
/// layout of commands it maps index paths through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PaletteCommand {
    /// The projects list (the Recent screen).
    GotoProjects,
    /// The directory picker — a new project.
    OpenNewProject,
    /// The open project's picker, stood up at `tab`.
    ShowTab(ProjectTab),
    /// The open project's leftovers staged **and** the staged review
    /// opened — `git add -A`, then the review of the index; with
    /// nothing left to stage, the review opens as it is.
    StageAll,
    /// Settings.
    GotoSettings,
    /// Settings, at the sub-menu page `page_ix` — the order of the
    /// pages as `screens/settings.rs` lays them out.
    SettingsPage(usize),
}

/// One palette entry as built: the row's presentation and the command
/// its confirm runs. Every field `Copy` — the entries are built once
/// and the groups replay from them.
#[derive(Clone, Copy, Debug)]
struct PaletteEntry {
    label: &'static str,
    icon: IconName,
    keywords: &'static [&'static str],
    command: PaletteCommand,
    disabled: bool,
}

/// One labelled group of entries: the rendered group and, in step with
/// its rows, the commands they stand for. Built together — the
/// confirmed index path (`section` = the group, `row` = the item)
/// maps through the same order, so it can never land on the wrong
/// command.
fn palette_group(
    label: &'static str,
    entries: impl IntoIterator<Item = PaletteEntry>,
) -> (CommandGroup, Vec<PaletteCommand>) {
    let mut group = CommandGroup::new().label(label);
    let mut commands = Vec::new();
    for entry in entries {
        group = group.item(
            CommandItem::new()
                .label(entry.label)
                .icon(entry.icon)
                // `copied`: the slice iterates as `&&str` otherwise.
                .keywords(entry.keywords.iter().copied())
                .disabled(entry.disabled),
        );
        commands.push(entry.command);
    }
    (group, commands)
}

/// The Settings group: the settings page itself, then one entry per
/// sub-menu — mirroring the pages' order — and their icons — in
/// `screens/settings.rs`.
fn settings_group() -> (CommandGroup, Vec<PaletteCommand>) {
    palette_group(
        "Settings",
        [
            PaletteEntry {
                label: "Settings",
                icon: IconName::Settings,
                keywords: &["preferences", "configure"],
                command: PaletteCommand::GotoSettings,
                disabled: false,
            },
            PaletteEntry {
                label: "LLM configuration",
                icon: IconName::Bot,
                keywords: &["llm", "model", "provider", "api key", "context"],
                command: PaletteCommand::SettingsPage(0),
                disabled: false,
            },
            PaletteEntry {
                label: "GitHub",
                icon: IconName::Github,
                keywords: &["sign in", "account", "auth"],
                command: PaletteCommand::SettingsPage(1),
                disabled: false,
            },
            PaletteEntry {
                label: "Language servers",
                icon: IconName::Cpu,
                keywords: &["lsp", "servers", "completion"],
                command: PaletteCommand::SettingsPage(2),
                disabled: false,
            },
            PaletteEntry {
                label: "UI settings",
                icon: IconName::Palette,
                keywords: &["theme", "appearance", "diff", "wrapping"],
                command: PaletteCommand::SettingsPage(3),
                disabled: false,
            },
            PaletteEntry {
                label: "About",
                icon: IconName::Info,
                keywords: &["version", "updates", "license"],
                command: PaletteCommand::SettingsPage(4),
                disabled: false,
            },
        ],
    )
}

/// The root view.
pub struct RediffApp {
    /// Set by the opener right after construction (the entity does not
    /// exist yet inside `new`); callbacks that outlive a render capture it
    /// instead of borrowing `self`.
    weak: Option<WeakEntity<Self>>,
    window_handle: AnyWindowHandle,
    focus_handle: FocusHandle,
    subscriptions: Vec<Subscription>,

    // Config & the startup gate.
    pub(crate) config_path: PathBuf,
    pub(crate) config: RediffConfig,
    /// Empty ⇒ the LLM is configured; otherwise the startup gate holds.
    pub(crate) gate_missing: Vec<String>,
    /// The gate is active: Settings shows the LLM tab and progress is
    /// blocked until it validates. Crate-visible: the review dialog
    /// tests host a page under the root and must stand the gate down —
    /// the machine's own config must not decide whether the stack draws.
    pub(crate) gate_blocking: bool,

    // The global UI settings — theme, diff style, highlighting, the
    // Tests filter, wrapping. Every screen reads them; the Settings page
    // and the review sidebar's View section write them through the
    // setters below, so persistence has one path.
    pub ui: UiSettings,

    // Navigation: a last-in-first-out stack of pages; the pages render
    // themselves, the root decides the transitions. Crate-visible: the
    // review dialog tests push a page onto it — the root draws only
    // what its own stack carries.
    pub(crate) stack: Entity<NavStackState>,
    /// A project open is in flight: the loading state takes the whole
    /// content area while this is set.
    opening: Option<PathBuf>,
    /// The opening pane's fun line: picked when an open starts, stood
    /// by the pane while it runs — the status bar carries the phases.
    opening_mood: String,
    /// The folder argument from argv, if any.
    folder_arg: Option<PathBuf>,

    // Pages that outlive their place on the stack: recents and settings
    // are built once and kept (the settings form preserves unsaved edits);
    // the project page is created per open and the root keeps it beyond
    // the stack's ownership, so the sidebar's current-project item can
    // navigate back to it even after the projects list replaced it on the
    // stack; review pages are created per use and the stack owns them.
    recent: Entity<RecentScreen>,
    settings: Entity<SettingsScreen>,
    /// The open project's page, kept alive by the root: the sidebar's
    /// current-project item navigates back to it. `None` until a project
    /// opens.
    current_project: Option<Entity<ProjectScreen>>,

    /// The PR watcher's baseline: the last fetched open pull-request
    /// list. The first fetch stands it up without toasting — what moved
    /// before the app opened is news the watcher never saw — and every
    /// fetch after it is judged against this. `None` until the first
    /// fetch lands, and again whenever the project changes or the
    /// integration falls away.
    pr_watch_baseline: Option<Vec<PullRequest>>,
    /// The repo of the pull-request fetch in flight: a tick with one
    /// standing skips — the replies must not interleave, and a slow API
    /// must not queue polls behind it. The repo rides so a reply that
    /// lands after the project changed is no longer this project's news.
    pr_watch_in_flight: Option<PathBuf>,
    /// The watcher toasted its error streak's first failure: a fetch
    /// that keeps failing stays quiet until one lands — the streak's
    /// complaint would otherwise re-toast every tick.
    pr_watch_error_toasted: bool,

    worker: WorkerHandle,
    /// Stamps every open job; results for superseded generations are
    /// ignored.
    generation: u64,
    /// Stamps every config-save's rebuild: the status bar's entry goes
    /// down only on the newest one's reply — an older rebuild landing
    /// behind a newer save must not carry the entry down while the
    /// newer one still runs.
    reconfigure_serial: u64,
    /// Notifications queued outside a render (worker replies land in async
    /// contexts with no `Window`) — drained at the top of every render.
    notifications: VecDeque<Notification>,
    /// The status bar's entries: `(key, text)` per ongoing activity —
    /// pull-request fetches, language-server downloads. Each reporter
    /// owns its key: setting replaces its own entry, clearing removes
    /// only it, and concurrent activities stand side by side. The bar
    /// itself renders only while an entry does. Crate-visible so the
    /// screens' tests can assert on what the bar carries.
    pub(crate) busy: Vec<(String, String)>,
    /// The hover docs card the review page's Ctrl/Cmd+hover raised —
    /// `None` while no card stands. The card rides the root rather than
    /// the page: the page's coordinate space is not the window's, and
    /// the card anchors at the mouse.
    hover_card: Option<HoverCard>,
    /// The card's measured size, cached per raise: the docs stand still
    /// while the card does, so one measurement serves every redraw
    /// until the next answer replaces the card.
    hover_card_size: Option<gpui_kit::Size<gpui_kit::Pixels>>,
    /// The card's keep-open region — the reach that holds the card up
    /// while the pointer travels from the word to it and rests inside
    /// ([`hover_card_holds`]). Set as the card renders, lowered with it.
    /// Crate-visible: the review's hover tests shape it directly.
    pub(crate) hover_card_region: Option<gpui_kit::Bounds<gpui_kit::Pixels>>,
    /// Vim's `g` prefix: the instant of the first `g`. A second `g`
    /// inside [`VIM_G_WINDOW`] is vim's `gg` — the conversation's top;
    /// a stale prefix re-arms instead of jumping, so the pair stands
    /// down on its own without any clearing.
    vim_g_pending: Option<std::time::Instant>,
}

/// How long vim's `gg` keeps its first `g`: a second one inside the
/// window jumps the conversation to its top, a stale prefix re-arms.
const VIM_G_WINDOW: std::time::Duration = std::time::Duration::from_millis(750);

impl RediffApp {
    pub fn new(folder_arg: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        let window_handle = window.window_handle();
        let worker = worker::spawn();

        // Config: the CLI-compatible loader. A load failure is a
        // notification, not a crash — the defaults stand in, and the gate
        // (if it bites) sends the user to Settings to fix it.
        let mut config = config::defaults();
        let mut config_path = config::config_path().unwrap_or_default();
        let mut load_error = None;
        match config::load() {
            Ok((loaded, path)) => {
                config = loaded;
                config_path = path;
            }
            Err(err) => load_error = Some(err),
        }
        let stack = cx.new(|_cx| NavStackState::new());
        let recent = cx.new(|cx| RecentScreen::new(window, cx));
        let recent_weak_self = recent.downgrade();
        recent.update(cx, |recent, _| recent.set_weak_self(recent_weak_self));
        let settings = cx.new(|cx| SettingsScreen::new(&config, None, window, cx));
        let settings_weak_self = settings.downgrade();
        settings.update(cx, |settings, _| settings.set_weak_self(settings_weak_self));

        let mut app = Self {
            weak: None,
            window_handle,
            focus_handle,
            subscriptions: Vec::new(),
            config_path,
            config,
            gate_missing: Vec::new(),
            gate_blocking: false,
            ui: UiSettings::load(),
            stack,
            opening: None,
            opening_mood: fun_line(),
            folder_arg,
            recent,
            settings,
            current_project: None,
            pr_watch_baseline: None,
            pr_watch_in_flight: None,
            pr_watch_error_toasted: false,
            worker,
            generation: 0,
            reconfigure_serial: 0,
            notifications: VecDeque::new(),
            busy: Vec::new(),
            hover_card: None,
            hover_card_size: None,
            hover_card_region: None,
            vim_g_pending: None,
        };

        // The stack emits on every change; the host re-renders on it.
        let stack_sub = cx.subscribe(&app.stack, |_app, _stack, _: &NavStackEvent, cx| {
            cx.notify();
        });
        app.subscriptions.push(stack_sub);

        if let Some(err) = load_error {
            // Queued without a render to pair with — the first render
            // drains it.
            app.queue(Toast::Error, format!("cannot load the config: {err}"));
        }
        app
    }

    /// Post-construction bootstrap, called by the window opener: the weak
    /// handles propagate to the pages that exist already (project and
    /// review are built later, once it is set), the theme policy applies,
    /// the focus-restoration policy is registered, the startup gate
    /// runs, and the update check goes out. Everything after `set_weak`
    /// can reach the root through it.
    pub fn initialize(
        &mut self,
        weak: WeakEntity<Self>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The re-entrancy guard stands up for the whole bootstrap — the
        // root is leased for it, and the pages' handles must not reach
        // back into it (see `crate::root_guard`). The root's id
        // registers with it: the tripwire in the weak helpers keys off
        // it from here on.
        let _guard = root_guard::RootUpdateGuard::new();
        root_guard::register_root(weak.entity_id().as_u64());
        self.set_weak(weak, cx);
        self.watch_system_appearance(window, cx);
        self.restore_focus_on_loss(window, cx);
        self.startup(window, cx);
        // The PR watcher rides the app itself: every
        // [`PR_WATCH_INTERVAL`](worker::PR_WATCH_INTERVAL) it fetches
        // the open project's pull-request list and toasts what moved —
        // on whatever page shows, the news is the app's, not the
        // page's. Inert until a project opens.
        Self::spawn_pr_watch(cx);
        // The check rides a thread of its own and answers over a
        // oneshot: the answer wakes the task below from that thread,
        // which the test scheduler reads as non-determinism — a late
        // one aborts the run outright. The harness gets no check:
        // tests stay off the wire, and the About page's button drives
        // the same code path when a check is wanted.
        if !cfg!(test) {
            Self::start_update_check(cx);
        }
    }

    /// The startup update check: the cached answer when one stands
    /// within its day (the check itself decides), otherwise the wire's
    /// — and an available update raises a toast with the release page's
    /// action. Failures stay silent beyond a log line: an update check
    /// never blocks or breaks the app it checks. An associated
    /// function: the check needs no instance of its own, only the
    /// context to spawn on and the weak handle the answer rides back.
    fn start_update_check(cx: &Context<Self>) {
        let rx = update::start_check(true);
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = match rx.await {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(message)) => {
                    tracing::warn!("the update check failed: {message}");
                    return;
                }
                Err(_) => {
                    tracing::warn!("the update check ended without an answer");
                    return;
                }
            };
            if let update::CheckOutcome::Available {
                latest,
                release_url,
            } = outcome
            {
                // The window may have closed underneath the check: a
                // toast with nowhere to land is no news.
                let _ = this.update(cx, |app, cx| {
                    app.notifications
                        .push_back(ui::notify::update_available(&latest, &release_url));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Focus never dies with the page that held it. When the focused
    /// element leaves the tree — a project open replaces the recent
    /// screen, a sidebar click replaces the current page — the window
    /// keeps pointing at the vanished element's handle: every key
    /// binding and text input on the new page then dies against the
    /// stale focus (the branch view's `/`, arrows and typing all stop
    /// working). GPUI reports the loss; the root handle takes focus
    /// back, the same default `startup` gives it, so the next page's
    /// keys work from the first keystroke.
    fn restore_focus_on_loss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focus_handle = self.focus_handle.clone();
        let subscription = cx.on_focus_lost(window, move |_app, window, cx| {
            window.focus(&focus_handle, cx);
        });
        self.subscriptions.push(subscription);
    }

    /// The weak handle, propagated to the pages that exist already.
    fn set_weak(&mut self, weak: WeakEntity<Self>, cx: &mut Context<Self>) {
        self.weak = Some(weak.clone());
        self.recent
            .update(cx, |recent, _| recent.set_weak(weak.clone()));
        self.settings
            .update(cx, |settings, _| settings.set_weak(weak));
    }

    /// Startup: the gate check and the argv folder open.
    fn startup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The root grabs keyboard focus right away: until some element is
        // focused, every keybinding and action (Quit, `/`) silently dies
        // until the user happens to click something. Focus through the
        // window at hand: `window_handle.update` cannot reach it yet —
        // during `build_root_view` the window slot is still empty.
        window.focus(&self.focus_handle, cx);

        self.gate_missing = config::missing_fields(&self.config);
        if self.gate_missing.is_empty() {
            // Recent is the root; a folder argument opens over it, with
            // the loading state covering the stack meanwhile.
            let recent = self.recent.clone();
            let stack = self.stack.clone();
            stack.update(cx, |stack, cx| {
                stack.push(recent, NavMotion::Immediate, cx);
            });
            if let Some(folder) = self.folder_arg.clone() {
                self.dispatch_open_project(folder, cx);
            }
        } else {
            // The startup gate: an incomplete LLM config opens into
            // Settings → LLM as the stack root — there is nowhere to go
            // back to until it validates. Quit stays available.
            self.gate_blocking = true;
            let settings = self.settings.clone();
            let stack = self.stack.clone();
            stack.update(cx, |stack, cx| {
                stack.push(settings, NavMotion::Immediate, cx);
            });
        }
    }

    // ------------------------------------------------------------------
    // Notifications
    // ------------------------------------------------------------------

    /// Queue a notification and re-render: the render drain pushes it
    /// through the window's notification layer. Queueing and notifying
    /// are one step, so no call site can forget the render that makes
    /// the toast appear.
    pub fn notify(&mut self, toast: Toast, message: impl Into<String>, cx: &mut Context<Self>) {
        self.queue(toast, message);
        cx.notify();
    }

    /// Queue without a render to pair with — construction-time failures
    /// only; the first render drains whatever accumulated.
    fn queue(&mut self, toast: Toast, message: impl Into<String>) {
        self.notifications.push_back(match toast {
            Toast::Error => ui::notify::error(message),
            Toast::Info => ui::notify::info(message),
            Toast::Success => ui::notify::success(message),
        });
    }

    /// Set or clear the status bar's entry under `key`: `Some(text)`
    /// shows it (replacing any entry the key already holds), `None`
    /// removes it. Concurrent activities stand under different keys;
    /// the bar itself renders only while an entry does.
    pub fn set_busy(&mut self, key: &str, text: Option<&str>, cx: &mut Context<Self>) {
        match text {
            Some(text) => match self.busy.iter_mut().find(|(k, _)| k == key) {
                Some((_, slot)) => text.clone_into(slot),
                None => self.busy.push((key.to_owned(), text.to_owned())),
            },
            None => self.busy.retain(|(k, _)| k != key),
        }
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Navigation
    // ------------------------------------------------------------------

    /// Sidebar → Settings: push the settings page over whatever is
    /// current; back pops to it. The page is persistent — its form keeps
    /// unsaved edits — so pushing it twice would stack duplicates.
    pub fn goto_settings(&mut self, cx: &mut Context<Self>) {
        if self.current_page::<SettingsScreen>(cx).is_some() {
            return;
        }
        let settings = self.settings.clone();
        let stack = self.stack.clone();
        stack.update(cx, |stack, cx| {
            stack.push(settings, NavMotion::Immediate, cx);
        });
        cx.notify();
    }

    /// Sidebar → Projects: the initial page with the project list. The
    /// stack resets to it — the list is the root of navigation from here
    /// on. The page is persistent, so it is kept and re-pushed, never
    /// rebuilt.
    pub fn goto_projects(&mut self, cx: &mut Context<Self>) {
        if self.current_page::<RecentScreen>(cx).is_some() {
            return;
        }
        let recent = self.recent.clone();
        let stack = self.stack.clone();
        stack.update(cx, |stack, cx| {
            stack.clear(cx);
            stack.push(recent, NavMotion::Immediate, cx);
        });
        cx.notify();
    }

    /// Sidebar → the current project: back to the open project's branch
    /// picker. A no-op while no project is open (the sidebar item is
    /// disabled then) or the picker is already on top.
    pub fn goto_project(&mut self, cx: &mut Context<Self>) {
        if self.current_page::<ProjectScreen>(cx).is_some() {
            return;
        }
        let Some(project) = self.current_project.clone() else {
            return;
        };
        let stack = self.stack.clone();
        stack.update(cx, |stack, cx| {
            stack.clear(cx);
            stack.push(project, NavMotion::Immediate, cx);
        });
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Command palette
    // ------------------------------------------------------------------

    /// Ctrl/Cmd+P: the command palette — a dialog hosting the
    /// component's [`Command`], the mouse-free way around. The entries'
    /// navigation runs off the confirm's index path: an item's own
    /// action would dispatch inside the dialog layer, out of the root
    /// div's reach, while the confirm carries the window the tab
    /// switch needs. The confirm closes the dialog; Escape is the
    /// Dialog's own (the palette propagates Cancel once the query is
    /// clear).
    fn open_command_palette(&self, window: &mut Window, cx: &mut Context<Self>) {
        // One palette at a time: a dialog already standing keeps its place.
        if window.has_active_dialog(cx) {
            return;
        }
        let Some(weak) = self.weak.clone() else {
            return;
        };
        let (groups, layout) = self.palette_layout(cx);

        // A fresh state per opening — query and highlight start clean.
        // Created before the dialog: the builder may run again when the
        // dialog layer rebuilds, and the state must not follow it there.
        let state = cx.new(|cx| CommandState::new(window, cx));
        let initial_focus = std::cell::Cell::new(true);

        window.open_dialog(cx, move |dialog, window, cx| {
            // The dialog shell takes focus on open; the query takes it
            // back on the first build, so typing works from the first
            // keystroke.
            if initial_focus.replace(false) {
                state.update(cx, |state, cx| state.focus(window, cx));
            }
            let state = state.clone();
            let weak = weak.clone();
            let layout = layout.clone();
            let groups = groups.clone();
            dialog
                .close_button(false)
                .p_0()
                .content(move |content, _, _| {
                    let weak = weak.clone();
                    let layout = layout.clone();
                    let mut command = Command::new(&state)
                        .large()
                        .bordered(false)
                        .placeholder("Type a command or search…")
                        .footer(|_, _, cx| {
                            h_flex()
                                .gap_3()
                                .px_3()
                                .py_2()
                                .border_t_1()
                                .border_color(cx.theme().border)
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child("↑↓ Navigate")
                                .child("Enter Select")
                                .child("Esc Close")
                        })
                        .on_confirm(move |index, window, cx| {
                            run_palette_command(&weak, &layout, &index, window, cx);
                            // The entry ran: the dialog's job is done. The
                            // cancel path stays the Dialog's own.
                            window.close_dialog(cx);
                        });
                    // The groups replay per render — the builder is
                    // re-runnable, so each pass stands them up from clones.
                    for (ix, group) in groups.iter().enumerate() {
                        if ix > 0 {
                            command = command.separator();
                        }
                        command = command.group(group.clone());
                    }
                    content.child(command)
                })
        });
    }

    /// The palette's entries: the rendered groups and, in step, the
    /// commands they stand for — the layout the confirm's index path
    /// maps through. Built from the root's standing state: the startup
    /// gate stands the navigating entries down (the sidebar hides then,
    /// and the palette keeps the same rule), the project tabs and the
    /// stage-all entry need an open project — and the stage-all stands
    /// only while there is work to do: leftovers to stage, or changes
    /// already staged. Neither standing, the entry stands down.
    fn palette_layout(&self, cx: &App) -> (Vec<CommandGroup>, Vec<Vec<PaletteCommand>>) {
        let gated = self.gate_blocking;
        let has_project = self.current_project.is_some();
        let has_work = self.current_project.as_ref().is_some_and(|project| {
            let screen = project.read(cx);
            screen.unstaged_count().is_some_and(|count| count > 0) || screen.has_staged_changes()
        });
        let (navigate, navigate_cmds) = palette_group(
            "Navigate",
            [
                PaletteEntry {
                    label: "Projects list",
                    icon: IconName::List,
                    keywords: &["projects", "recent", "home"],
                    command: PaletteCommand::GotoProjects,
                    disabled: gated,
                },
                PaletteEntry {
                    label: "Open new project",
                    icon: IconName::FolderPlus,
                    keywords: &["open", "folder", "new", "repository"],
                    command: PaletteCommand::OpenNewProject,
                    disabled: gated,
                },
            ],
        );
        let (project, project_cmds) = palette_group(
            "Project",
            [
                PaletteEntry {
                    label: "Pull requests",
                    icon: IconName::GitPullRequest,
                    keywords: &["prs", "github", "open"],
                    command: PaletteCommand::ShowTab(ProjectTab::PullRequests),
                    disabled: gated || !has_project,
                },
                PaletteEntry {
                    label: "Local branches",
                    icon: IconName::GitBranch,
                    keywords: &["branch", "git"],
                    command: PaletteCommand::ShowTab(ProjectTab::Local),
                    disabled: gated || !has_project,
                },
                PaletteEntry {
                    label: "Remote branches",
                    icon: IconName::GitFork,
                    keywords: &["branch", "remote", "origin", "tracking"],
                    command: PaletteCommand::ShowTab(ProjectTab::Remote),
                    disabled: gated || !has_project,
                },
                PaletteEntry {
                    label: "Stage all and open review",
                    icon: IconName::PackagePlus,
                    keywords: &[
                        "stage",
                        "open",
                        "review",
                        "add",
                        "git",
                        "uncommitted",
                        "index",
                    ],
                    command: PaletteCommand::StageAll,
                    disabled: gated || !has_project || !has_work,
                },
            ],
        );
        let (settings, settings_cmds) = settings_group();
        let groups = vec![navigate, project, settings];
        let layout = vec![navigate_cmds, project_cmds, settings_cmds];
        (groups, layout)
    }

    /// The current page as a given screen type, if that is what is on top.
    fn current_page<T: 'static>(&self, cx: &App) -> Option<Entity<T>> {
        self.stack.read(cx).current().cloned()?.downcast::<T>().ok()
    }

    /// The topbar's search input: the current page's own search state.
    /// `None` — the bar carries no search — on Settings (which has no
    /// search of its own and is where the startup gate holds the app),
    /// while a project open covers the stack, and before any page
    /// lands. Every other screen owns a search input, so the bar stands
    /// over all of them.
    fn topbar_search(
        &self,
        cx: &App,
    ) -> Option<gpui_kit::Entity<gpui_kit::component::input::InputState>> {
        if self.opening.is_some() || self.gate_blocking {
            return None;
        }
        if self.current_page::<SettingsScreen>(cx).is_some() {
            return None;
        }
        if let Some(recent) = self.current_page::<RecentScreen>(cx) {
            return Some(recent.read(cx).search.clone());
        }
        if let Some(project) = self.current_page::<ProjectScreen>(cx) {
            return Some(project.read(cx).search.clone());
        }
        if let Some(review) = self.current_page::<ReviewScreen>(cx) {
            return review.read(cx).search.clone();
        }
        None
    }

    /// Which page the sidebar highlights — or `None` when the sidebar is
    /// hidden entirely: the diff viewer takes the whole window, and the
    /// startup gate holds the app on Settings with nowhere to navigate to.
    fn sidebar_page(&self, cx: &App) -> Option<ui::sidebar::SidebarPage> {
        use ui::sidebar::SidebarPage;
        if self.gate_blocking || self.current_page::<ReviewScreen>(cx).is_some() {
            return None;
        }
        if self.current_page::<RecentScreen>(cx).is_some() {
            return Some(SidebarPage::Projects);
        }
        if self.current_page::<ProjectScreen>(cx).is_some() {
            return Some(SidebarPage::Project);
        }
        if self.current_page::<SettingsScreen>(cx).is_some() {
            return Some(SidebarPage::Settings);
        }
        None
    }

    // ------------------------------------------------------------------
    // Opening projects
    // ------------------------------------------------------------------

    /// The Recent view's Open button: the directory picker. Takes a weak
    /// handle (the picker fires from plain click handlers); spawning needs
    /// only an immutable app context.
    pub fn open_folder_dialog(weak: &WeakEntity<Self>, cx: &App) {
        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open a repository folder".into()),
        });
        let weak = weak.clone();
        cx.spawn(async move |cx| {
            // A cancelled prompt resolves to None — simply stay put.
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(folder) = paths.into_iter().next()
                && let Some(app) = weak.upgrade()
            {
                // The open updates the root — the guard stands the
                // re-entrancy wire up for it (`crate::root_guard`).
                let _guard = root_guard::RootUpdateGuard::new();
                app.update(cx, |app, cx| app.dispatch_open_project(folder, cx));
            }
        })
        .detach();
    }

    /// Kick the worker at `folder`: repo-root check, branch list, current
    /// marker. On success the stack is replaced by the new project; on
    /// failure the app stays where it is and notifies. The status bar
    /// carries the open's phases from the dispatch through the outcome;
    /// the opening pane stands on its own mood.
    pub(crate) fn dispatch_open_project(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.opening = Some(folder.clone());
        self.opening_mood = fun_line();
        // The bar's first word while the open runs: the phases take
        // over from the first progress event.
        self.set_busy(
            BUSY_OPEN_PROJECT,
            Some(&format!("Opening {}…", entity::display_name(&folder))),
            cx,
        );

        let (tx, rx) = futures::channel::oneshot::channel();
        let (progress_tx, progress_rx) = futures::channel::mpsc::unbounded();
        if !self.worker.send(worker::Job::OpenProject {
            folder: folder.clone(),
            config: self.config.clone(),
            reply: tx,
            progress: progress_tx,
        }) {
            self.opening = None;
            self.set_busy(BUSY_OPEN_PROJECT, None, cx);
            self.notify(
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            return;
        }
        Self::drain_open_progress(progress_rx, generation, cx);

        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(app) = this.upgrade() {
                // The open's outcome updates the root — the guard
                // stands the re-entrancy wire up for it (`crate::root_guard`).
                let _guard = root_guard::RootUpdateGuard::new();
                app.update(cx, |app, cx| {
                    app.on_open_outcome(generation, folder, outcome, cx);
                });
            }
        })
        .detach();
    }

    /// Drain an open's progress events onto the status bar: every phase
    /// stands as the bar's open-project entry. The guards mirror the
    /// dispatch's: a superseded open (its generation gone) or one that
    /// already ended (the opening state down) leaves the entry to
    /// whatever stands next — the drain simply stops.
    fn drain_open_progress(
        mut progress: futures::channel::mpsc::UnboundedReceiver<worker::OpenProgress>,
        generation: u64,
        cx: &Context<Self>,
    ) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            while let Some(phase) = progress.next().await {
                let Some(app) = this.upgrade() else {
                    break;
                };
                let live = app.update(cx, |app, cx| {
                    if app.generation != generation || app.opening.is_none() {
                        return false;
                    }
                    app.set_busy(BUSY_OPEN_PROJECT, Some(open_progress_line(&phase)), cx);
                    true
                });
                if !live {
                    break;
                }
            }
        })
        .detach();
    }

    fn on_open_outcome(
        &mut self,
        generation: u64,
        folder: PathBuf,
        outcome: Option<Outcome>,
        cx: &mut Context<Self>,
    ) {
        // A superseded job (or one whose reply was dropped): ignore it.
        if generation != self.generation {
            return;
        }
        self.opening = None;
        // The open is over: the bar's entry goes with it — the phases
        // stand no longer, whatever the answer was.
        self.set_busy(BUSY_OPEN_PROJECT, None, cx);
        match outcome {
            Some(Outcome::Project(Ok(info))) => self.project_opened(folder, info, cx),
            Some(Outcome::Project(Err(err))) => {
                self.notify(Toast::Error, err, cx);
            }
            _ => {
                self.notify(Toast::Error, "the project open was lost — try again", cx);
            }
        }
    }

    /// A project landed: build the Project page around it and hand the
    /// whole stack to it — there is no way back to whatever was open
    /// before. The recents entry is written by the Recent page.
    fn project_opened(
        &mut self,
        folder: PathBuf,
        info: worker::ProjectInfo,
        cx: &mut Context<Self>,
    ) {
        // The old project's page goes with the stack below: whatever it
        // was busy with (a pull-request fetch in flight, a download's
        // last word) is stale now — the bar starts clean, and the new
        // page's own fetch sets its entry a moment later.
        self.busy.clear();
        self.recent
            .update(cx, |recent, _| recent.remember(folder.clone()));

        let weak = self.weak.clone();
        let window_handle = self.window_handle;
        let worker = self.worker.clone();
        // The title reads the folder name; snapshot it before the folder
        // moves into the page-creation closure.
        let title = entity::display_name(&folder);
        let page_stack = self.stack.clone();
        let created = self.window_handle.update(cx, move |_view, window, cx| {
            cx.new(|cx| {
                ProjectScreen::new(
                    weak,
                    page_stack,
                    folder.clone(),
                    &info,
                    window_handle,
                    worker,
                    window,
                    cx,
                )
            })
        });
        let Ok(project) = created else {
            self.notify(Toast::Error, "the window closed underneath us", cx);
            return;
        };
        let weak_self = project.downgrade();
        project.update(cx, |project, cx| project.set_weak_self(weak_self, cx));
        // The pull-request list rides the open: the worker reads the
        // origin, and — when it is a GitHub one and a sign-in is
        // stored — the API's open requests land in the picker. The
        // bar's entry is set here, on the root itself: this is the
        // root's own update, and the screen setting it through the
        // root's handle would nest into it.
        if project.update(cx, |project, cx| project.fetch_pull_requests(cx)) {
            self.set_busy(BUSY_PULL_REQUESTS, Some("Fetching pull requests…"), cx);
        }
        // The root keeps the page beyond the stack: the sidebar's
        // current-project item navigates back to it even after the
        // projects list replaced it on the stack.
        self.current_project = Some(project.clone());
        // The PR watcher starts over on the new project: the old
        // project's baseline is no news for this one, and a fetch of
        // the old one in flight is no longer this project's business —
        // its reply is dropped by the in-flight guard when it lands.
        self.pr_watch_baseline = None;
        self.pr_watch_in_flight = None;
        self.pr_watch_error_toasted = false;
        let stack = self.stack.clone();
        stack.update(cx, |stack, cx| {
            stack.clear(cx);
            stack.push(project, NavMotion::Immediate, cx);
        });
        self.set_title(&title, cx);
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Cross-screen effects the screens cannot do themselves
    // ------------------------------------------------------------------

    /// The Settings screen wrote a valid config: reload it (env overrides
    /// still win at runtime) and re-check the gate — when the gate was
    /// what held the app on Settings, lift it and continue with the
    /// normal startup flow.
    pub fn config_saved(&mut self, cx: &mut Context<Self>) {
        match config::load() {
            Ok((config, path)) => {
                self.config = config;
                self.config_path = path;
            }
            Err(err) => self.notify(Toast::Error, format!("cannot reload the config: {err}"), cx),
        }
        self.gate_missing = config::missing_fields(&self.config);
        // The open project's splitters were built from the old config:
        // rebuild them on their existing repos, and carry the new config
        // into the session. The bar's entry stands while the rebuild runs
        // — a review dispatched behind it waits on the worker's single
        // thread, and the bar says so. (The pull-request list does not ride
        // along: it refreshes on the next project entry, cached until
        // then.)
        self.reconfigure_serial += 1;
        let serial = self.reconfigure_serial;
        let (tx, rx) = futures::channel::oneshot::channel();
        if self.worker.send(worker::Job::Reconfigure {
            config: self.config.clone(),
            reply: tx,
        }) {
            self.set_busy(BUSY_RECONFIGURE, Some("Applying settings…"), cx);
            cx.spawn(async move |this: WeakEntity<Self>, cx| {
                // The rebuild's answer — or the worker's absence — both
                // end the wait: a dropped reply means the worker went
                // away, and the entry must not stand on it.
                let _ = rx.await;
                if let Some(app) = this.upgrade() {
                    app.update(cx, |app, cx| {
                        // A newer save stands: its entry stays up until
                        // its own rebuild lands.
                        if app.reconfigure_serial == serial {
                            app.set_busy(BUSY_RECONFIGURE, None, cx);
                        }
                    });
                }
            })
            .detach();
        } else {
            tracing::warn!("the review worker is gone — the new config applies on reopen");
        }
        if self.gate_blocking && self.gate_missing.is_empty() {
            self.gate_blocking = false;
            if let Some(folder) = self.folder_arg.clone() {
                self.dispatch_open_project(folder, cx);
            } else {
                let recent = self.recent.clone();
                let stack = self.stack.clone();
                stack.update(cx, |stack, cx| {
                    stack.replace(recent, NavMotion::Immediate, cx);
                });
            }
        }
        cx.notify();
    }

    /// Re-fetch the open project's pull requests, if a project is open —
    /// the GitHub sign-in changed (one stood or fell), and the picker's
    /// pull-request section stands or falls with it. The status bar's
    /// entry rides the fetch, the same way the project open stands it.
    pub fn refresh_project_pull_requests(&mut self, cx: &mut Context<Self>) {
        let Some(project) = self.current_project.clone() else {
            return;
        };
        if project.update(cx, |project, cx| project.fetch_pull_requests(cx)) {
            self.set_busy(BUSY_PULL_REQUESTS, Some("Fetching pull requests…"), cx);
        }
    }

    // ------------------------------------------------------------------
    // The pull-request watcher
    // ------------------------------------------------------------------

    /// The watcher's loop: every [`PR_WATCH_INTERVAL`](worker::PR_WATCH_INTERVAL)
    /// it wakes, upgrades its handle, and lets
    /// [`pr_watch_tick`](Self::pr_watch_tick) judge whether a project
    /// stands to watch. The loop rides the root entity: it dies with
    /// the app, and a tick with no project open simply sleeps again.
    fn spawn_pr_watch(cx: &Context<Self>) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            loop {
                cx.background_executor()
                    .timer(worker::PR_WATCH_INTERVAL)
                    .await;
                let Some(app) = this.upgrade() else {
                    return;
                };
                // The tick stands the re-entrancy wire up for its
                // duration (`crate::root_guard`): the guard lives
                // inside the update, where the root's lease does.
                app.update(cx, |app, cx| {
                    let _guard = root_guard::RootUpdateGuard::new();
                    app.pr_watch_tick(cx);
                });
            }
        })
        .detach();
    }

    /// One watcher tick: fetch the open project's pull-request list —
    /// when a project stands and no fetch is already in flight — and
    /// let [`on_pr_watch_outcome`](Self::on_pr_watch_outcome) judge the
    /// answer. The fetch rides the same job the picker's open-time
    /// fetch does; the watcher simply asks on its own cadence, and its
    /// answer is its own — the status bar's entry stays the screen's.
    fn pr_watch_tick(&mut self, cx: &Context<Self>) {
        // No project open, or one standing up: nothing to watch yet.
        if self.opening.is_some() {
            return;
        }
        let Some(project) = self.current_project.clone() else {
            return;
        };
        // A fetch in flight speaks for itself: the replies must not
        // interleave, and a slow API must not queue polls behind it.
        if self.pr_watch_in_flight.is_some() {
            return;
        }
        let repo = project.read(cx).repo_root().to_path_buf();
        self.pr_watch_in_flight = Some(repo.clone());
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::FetchPullRequests {
            repo: repo.clone(),
            reply: tx,
        }) {
            self.pr_watch_in_flight = None;
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            let Some(app) = this.upgrade() else {
                return;
            };
            app.update(cx, |app, cx| {
                // The answer stands the re-entrancy wire up for its
                // duration (`crate::root_guard`): a synchronous reach
                // back to the root through a screen's handle trips
                // here with the sanctioned patterns named, instead of
                // panicking the entity map opaquely. The page's
                // reactions ride `cx.defer` — they run at the flush,
                // past the guard and the lease alike.
                let _guard = root_guard::RootUpdateGuard::new();
                app.on_pr_watch_outcome(&repo, outcome, cx);
            });
        })
        .detach();
    }

    /// The watcher's fetch answered. The first successful fetch stands
    /// the baseline up without toasting — what moved before the app
    /// opened is news the watcher never saw — and every fetch after it
    /// is judged against the baseline: the updates toast, the review
    /// page on top reacts to the request it reviews, and the picker's
    /// list stands fresh. A failed fetch toasts its streak's first
    /// complaint and stays quiet until one lands; an answer that is no
    /// list — the integration fell away, the job was dropped — leaves
    /// the state as it stands.
    fn on_pr_watch_outcome(
        &mut self,
        repo: &std::path::Path,
        outcome: Option<Outcome>,
        cx: &mut Context<Self>,
    ) {
        // The reply of a fetch the watcher has moved past — a project
        // switch dropped its in-flight state — is no longer this
        // project's news.
        if self.pr_watch_in_flight.as_deref() != Some(repo) {
            return;
        }
        self.pr_watch_in_flight = None;
        match outcome {
            Some(Outcome::PullRequests(Ok(Some(fresh)))) => {
                self.pr_watch_error_toasted = false;
                let previous = self.pr_watch_baseline.take();
                self.pr_watch_baseline = Some(fresh.clone());
                // The first fetch: the baseline stands, no news. Every
                // fetch after it is judged against the last one.
                if let Some(previous) = previous {
                    let updates = diff_pull_requests(&previous, &fresh);
                    if !updates.is_empty() {
                        self.notify_pull_request_updates(&updates, cx);
                    }
                }
                self.forward_pull_requests(&fresh, cx);
            }
            Some(Outcome::PullRequests(Ok(None))) => {
                // The integration fell away — no origin, no sign-in:
                // the baseline falls with it, and the next fetch that
                // lands stands a fresh one without toasting its own
                // arrival.
                self.pr_watch_baseline = None;
            }
            Some(Outcome::PullRequests(Err(err))) => {
                tracing::warn!("the pull-request watch fetch failed: {err}");
                // The streak's first complaint toasts; the rest of the
                // streak stays quiet — a fetch that keeps failing would
                // otherwise re-toast every tick.
                if !self.pr_watch_error_toasted {
                    self.pr_watch_error_toasted = true;
                    self.notify(Toast::Error, err, cx);
                }
            }
            // The job was dropped or the worker went away mid-fetch:
            // the next tick asks again.
            _ => {}
        }
    }

    /// The watcher's updates as toasts — one per request that moved —
    /// and the reactions the review page on top owes them: a head move
    /// raises its outdated banner (the re-split fetches the fresh head
    /// and re-runs the review on it), an update refreshes the discussion
    /// of the request it reviews.
    fn notify_pull_request_updates(
        &mut self,
        updates: &[PullRequestUpdate],
        cx: &mut Context<Self>,
    ) {
        let review = self.current_page::<ReviewScreen>(cx);
        for update in updates {
            let (message, moved) = match update {
                PullRequestUpdate::HeadMoved { number } => {
                    (format!("New commits on pull request #{number}"), *number)
                }
                PullRequestUpdate::Updated { number } => {
                    (format!("Pull request #{number} was updated"), *number)
                }
                PullRequestUpdate::Opened { number } => {
                    (format!("New pull request #{number}"), *number)
                }
                PullRequestUpdate::NoLongerOpen { number } => (
                    format!("Pull request #{number} was merged or closed"),
                    *number,
                ),
            };
            self.notify(Toast::Info, message, cx);
            // Only the review page on top reacts — and only to the
            // request it reviews.
            let Some(review) = review.as_ref() else {
                continue;
            };
            let theirs = matches!(
                &review.read(cx).target,
                worker::ReviewTarget::PullRequest { number, .. } if *number == moved
            );
            if !theirs {
                continue;
            }
            // The reactions ride the end of the effect cycle, not
            // this update: the watcher's answer lands inside a root
            // update, and the page's reaction — the discussion
            // refresh's status entry reaches the root — would panic
            // the entity map reaching the root through a screen's
            // handle while the root stands leased. The deferral runs
            // them once the root's lease is over: `cx.defer` is the
            // documented escape hatch (`crate::root_guard`).
            let review = review.clone();
            match update {
                PullRequestUpdate::HeadMoved { .. } => {
                    cx.defer(move |cx| {
                        review.update(cx, ReviewScreen::note_pr_head_moved);
                    });
                }
                PullRequestUpdate::Updated { .. } => {
                    cx.defer(move |cx| {
                        review.update(cx, ReviewScreen::note_pr_request_updated);
                    });
                }
                PullRequestUpdate::Opened { .. } | PullRequestUpdate::NoLongerOpen { .. } => {}
            }
        }
    }

    /// Stand the picker's list up on the watcher's fresh fetch — and
    /// the cache with it. The rows swap only when what they show moved:
    /// a list differing only in the head or the activity stamp leaves
    /// the picker — and its selection — undisturbed.
    fn forward_pull_requests(&self, pulls: &[PullRequest], cx: &mut Context<Self>) {
        let Some(project) = self.current_project.clone() else {
            return;
        };
        let repo = project.read(cx).repo_root().to_path_buf();
        let swapped = project.update(cx, |project, cx| project.apply_pulled_requests(pulls, cx));
        if swapped {
            // The fresh list stands in the cache too: the next entry
            // stands up on it at once.
            pr_cache::store(pr_cache::default_dir().as_deref(), &repo, pulls);
        }
    }

    /// The UI settings — the write path every screen goes through. Each
    /// setter persists and notifies; the theme one additionally swaps
    /// the global theme through the policy in `theme.rs`.
    pub fn set_theme(&mut self, name: Option<&str>, cx: &mut Context<Self>) {
        self.ui.theme = name.map(str::to_owned);
        self.ui.save();
        self.apply_theme_pref(name, cx);
    }

    /// The diff style: persisted here; open review pages pick the setting
    /// up when they render.
    pub fn set_diff_mode(&mut self, mode: DiffModePref, cx: &mut Context<Self>) {
        self.ui.diff_mode = mode;
        self.ui.save();
        cx.notify();
    }

    /// Syntax highlighting: persisted here; the review view reads it when
    /// it renders.
    pub fn set_syntax_highlight(&mut self, on: bool, cx: &mut Context<Self>) {
        self.ui.syntax_highlight = on;
        self.ui.save();
        cx.notify();
    }

    /// The Tests filter: persisted here; live review pages apply it on
    /// the menu click, future ones read it when they render.
    pub fn set_tests_filter(&mut self, filter: TestsFilter, cx: &mut Context<Self>) {
        self.ui.tests_filter = filter;
        self.ui.save();
        cx.notify();
    }

    /// Line wrapping: persisted here; the review view reads it when it
    /// renders.
    pub fn set_wrap(&mut self, on: bool, cx: &mut Context<Self>) {
        self.ui.wrap = on;
        self.ui.save();
        cx.notify();
    }

    /// Theme policy hand-off: an explicit choice wins, with none the app
    /// follows the system appearance.
    fn apply_theme_pref(&self, name: Option<&str>, cx: &mut Context<Self>) {
        let _ = self.window_handle.update(cx, |_view, window, cx| {
            theme::apply(name, window, cx);
        });
        cx.notify();
    }

    /// Theme policy: apply the saved choice now, and keep the two in step
    /// for as long as the app runs — the Linux wayland backend reads the
    /// color scheme via xdg-desktop-portal and fires the window's
    /// appearance observers whenever it flips. While no explicit theme is
    /// pinned, every flip re-syncs.
    fn watch_system_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A saved theme that no longer exists in the registry is stale:
        // fall back to the system rather than render an unknown theme.
        let pinned = self
            .ui
            .theme
            .as_deref()
            .filter(|name| theme::is_registered(name, cx))
            .map(str::to_owned);
        if pinned.is_none() {
            self.ui.theme = None;
        }
        theme::apply(pinned.as_deref(), window, cx);
        let weak = self.weak.clone();
        let subscription = window.observe_window_appearance(move |window, cx| {
            entity::with_weak(weak.as_ref(), cx, |app, cx| {
                if app.ui.theme.is_none() {
                    theme::follow_system(window, cx);
                }
            });
        });
        self.subscriptions.push(subscription);
    }

    // ------------------------------------------------------------------
    // Window chrome
    // ------------------------------------------------------------------

    /// `Rediff {repo folder name}` once a project is open.
    fn set_title(&self, name: &str, cx: &mut Context<Self>) {
        let _ = self.window_handle.update(cx, move |_view, window, _cx| {
            window.set_window_title(&format!("Rediff {name}"));
        });
    }

    /// Arrow/Enter drive the page's list instead of moving the caret.
    /// Two focus states route here: the topbar search holding focus —
    /// the input owns those keys in its own key context, and the list
    /// never takes focus while typing — and no input holding focus at
    /// all (the root handle does, or nothing does), where the arrows
    /// walk the current page's list with nothing typed. Captured on the
    /// root — an ancestor of both — so every other input (Settings, the
    /// comment composer) keeps its keys.
    fn capture_search_keys(
        root: gpui_kit::Div,
        recent: Option<&Entity<RecentScreen>>,
        project: Option<&Entity<ProjectScreen>>,
        review: Option<&Entity<ReviewScreen>>,
        root_focus: &FocusHandle,
    ) -> gpui_kit::Div {
        root.capture_action({
            let recent = recent.cloned();
            let project = project.cloned();
            let review = review.cloned();
            let root_focus = root_focus.clone();
            move |_: &MoveDown, window, cx| match nav_target(
                recent.as_ref(),
                project.as_ref(),
                review.as_ref(),
                &root_focus,
                window,
                cx,
            ) {
                NavTarget::Recent(screen) => {
                    screen.update(cx, |screen, cx| screen.navigate_search(true, cx));
                    cx.stop_propagation();
                }
                NavTarget::Project(screen) => {
                    screen.update(cx, |screen, cx| screen.navigate_search(true, window, cx));
                    cx.stop_propagation();
                }
                NavTarget::Review(screen) => {
                    // The conversation while the Discussion tab stands,
                    // the chunks otherwise — the page's own step.
                    screen.update(cx, |screen, cx| screen.navigate(true, cx));
                    cx.stop_propagation();
                }
                NavTarget::None => {}
            }
        })
        .capture_action({
            let recent = recent.cloned();
            let project = project.cloned();
            let review = review.cloned();
            let root_focus = root_focus.clone();
            move |_: &MoveUp, window, cx| match nav_target(
                recent.as_ref(),
                project.as_ref(),
                review.as_ref(),
                &root_focus,
                window,
                cx,
            ) {
                NavTarget::Recent(screen) => {
                    screen.update(cx, |screen, cx| screen.navigate_search(false, cx));
                    cx.stop_propagation();
                }
                NavTarget::Project(screen) => {
                    screen.update(cx, |screen, cx| screen.navigate_search(false, window, cx));
                    cx.stop_propagation();
                }
                NavTarget::Review(screen) => {
                    screen.update(cx, |screen, cx| screen.navigate(false, cx));
                    cx.stop_propagation();
                }
                NavTarget::None => {}
            }
        })
        .capture_action({
            let recent = recent.cloned();
            let project = project.cloned();
            let review = review.cloned();
            let root_focus = root_focus.clone();
            move |_: &Enter, window, cx| {
                // The review screen confirms nothing: its chunks switch
                // live on the arrow step. In the find bar Enter steps
                // the matches — that capture sits closer to the input.
                let handled = match nav_target(
                    recent.as_ref(),
                    project.as_ref(),
                    review.as_ref(),
                    &root_focus,
                    window,
                    cx,
                ) {
                    NavTarget::Recent(screen) => {
                        // The window rides along: confirming may clear
                        // the filter, and the box takes the window key
                        // dispatch already holds.
                        screen.update(cx, |screen, cx| screen.confirm_search(window, cx))
                    }
                    NavTarget::Project(screen) => screen.update(cx, ProjectScreen::confirm_search),
                    NavTarget::Review(_) | NavTarget::None => false,
                };
                if handled {
                    cx.stop_propagation();
                }
            }
        })
    }

    /// The window's actions on the root element: quit, the topbar
    /// search's `/`, the command palette's Ctrl/Cmd+P and ESC, the
    /// conversation's vim walk and the tab cycle, the diff viewer's
    /// find bar and change jumps, and the running split's cancel — the
    /// root only knows which page is on top. The bare-character
    /// bindings (`/`, `n`, `p`, `j`, `k`, `g`, `G`) let a character
    /// through while a text input holds the caret — see
    /// [`text_input_focused`].
    ///
    /// Plain closures, not `cx.listener`: a listener dispatches against
    /// the root entity and leases it for the whole body — and a screen
    /// reached from one that bounces back into the root (a cancel's
    /// trip home clears the hover card through its handle, above all)
    /// would panic the entity map. The closures hold the root's weak
    /// handle instead: each root update stands short and guarded — the
    /// re-entrancy wire (`crate::root_guard`) stands over it — and the
    /// calls that bounce run at depth zero, after the update ends. The
    /// shape `capture_search_keys` already uses.
    fn window_actions(root: gpui_kit::Div, weak: Option<&WeakEntity<Self>>) -> gpui_kit::Div {
        let root = root
            .on_action(|_: &Quit, _window, cx| {
                cx.quit();
            })
            .on_action({
                let weak = weak.cloned();
                move |_: &OpenCommandPalette, window, cx| {
                    // Ctrl/Cmd+P raises the command palette. A chord, not a
                    // character: no text input claims it first, so the palette
                    // stands up from wherever the caret is.
                    entity::with_weak(weak.as_ref(), cx, |this, cx| {
                        // The root stands leased for this update — the
                        // wire stands up inside it, where a bounce
                        // would trip.
                        let _guard = root_guard::RootUpdateGuard::new();
                        this.open_command_palette(window, cx);
                    });
                }
            })
            .on_action({
                let weak = weak.cloned();
                move |_: &FocusSearch, window, cx| {
                    // `/` inside a text input is text: the character
                    // propagates into the input and the focus stays where it
                    // is.
                    if text_input_focused(window) {
                        cx.propagate();
                        return;
                    }
                    // The topbar search belongs to the page on top; the
                    // root only knows which one that is. The window goes
                    // along: the screens focus through it directly, since
                    // a `window_handle.update` from inside key dispatch
                    // would re-enter `update_window` and fail.
                    entity::with_weak(weak.as_ref(), cx, |this, cx| {
                        let _guard = root_guard::RootUpdateGuard::new();
                        if let Some(recent) = this.current_page::<RecentScreen>(cx) {
                            recent.update(cx, |screen, cx| screen.focus_search(window, cx));
                        } else if let Some(project) = this.current_page::<ProjectScreen>(cx) {
                            project.update(cx, |screen, cx| screen.focus_search(window, cx));
                        } else if let Some(review) = this.current_page::<ReviewScreen>(cx) {
                            review.update(cx, |screen, cx| screen.focus_search(window, cx));
                        }
                    });
                }
            })
            .on_action({
                let weak = weak.cloned();
                move |_: &Escape, window, cx| {
                    // ESC gives the topbar search back to the window: the root
                    // takes focus from the input, so the page's keys (`/` again,
                    // the arrows) work from the first keystroke. The input's own
                    // Escape handling propagates the action here; only when the
                    // search actually holds focus does it fire — every other
                    // input keeps its Escape.
                    entity::with_weak(weak.as_ref(), cx, |this, cx| {
                        let _guard = root_guard::RootUpdateGuard::new();
                        if let Some(search) = this.topbar_search(cx)
                            && search_focused(&search, window, cx)
                        {
                            window.focus(&this.focus_handle, cx);
                            return;
                        }
                        // …and closes the diff viewer's find bar when its input
                        // holds focus — the two never compete for the keystroke.
                        if let Some(review) = this.current_page::<ReviewScreen>(cx) {
                            review.update(cx, |review, cx| {
                                review.escape_find(window, cx);
                            });
                        }
                    });
                }
            });
        let root = Self::discussion_window_actions(root, weak);
        Self::diff_window_actions(root, weak)
    }

    /// The conversation's keyboard walk at the window level: vim's
    /// motions over the review page — `j`/`k` step its list, `G` and
    /// `gg` jump the conversation's ends, `g` arms the pair — and
    /// Ctrl+Tab's cycle over the review page's tabs. The bare
    /// characters keep the discipline `/`, `n`, and `p` keep: inside a
    /// text input they are text, and the stroke propagates into the
    /// caret; the chord claims no input.
    ///
    /// The step may read the root's own settings — the chunks' Tests
    /// filter rides the review's weak handle back to it — so the
    /// review's update runs unleased: the entity lifts out of a short
    /// guarded stand first, and the step runs after it ends, the shape
    /// [`capture_search_keys`] keeps from the other side.
    fn discussion_window_actions(
        root: gpui_kit::Div,
        weak: Option<&WeakEntity<Self>>,
    ) -> gpui_kit::Div {
        root.on_action({
            let weak = weak.cloned();
            move |_: &review::VimDown, window, cx| {
                // `j` inside a text input is text, not a step.
                if text_input_focused(window) {
                    cx.propagate();
                    return;
                }
                let review = entity::with_weak(weak.as_ref(), cx, |this, cx| {
                    let _guard = root_guard::RootUpdateGuard::new();
                    this.current_page::<ReviewScreen>(cx)
                })
                .flatten();
                if let Some(review) = review {
                    review.update(cx, |review, cx| review.navigate(true, cx));
                }
            }
        })
        .on_action({
            let weak = weak.cloned();
            move |_: &review::VimUp, window, cx| {
                // `k` inside a text input is text, not a step.
                if text_input_focused(window) {
                    cx.propagate();
                    return;
                }
                let review = entity::with_weak(weak.as_ref(), cx, |this, cx| {
                    let _guard = root_guard::RootUpdateGuard::new();
                    this.current_page::<ReviewScreen>(cx)
                })
                .flatten();
                if let Some(review) = review {
                    review.update(cx, |review, cx| review.navigate(false, cx));
                }
            }
        })
        .on_action({
            let weak = weak.cloned();
            move |_: &review::GoToLastComment, window, cx| {
                // `G` inside a text input is text, not a jump.
                if text_input_focused(window) {
                    cx.propagate();
                    return;
                }
                let review = entity::with_weak(weak.as_ref(), cx, |this, cx| {
                    let _guard = root_guard::RootUpdateGuard::new();
                    this.current_page::<ReviewScreen>(cx)
                })
                .flatten();
                if let Some(review) = review {
                    review.update(cx, ReviewScreen::go_to_last_comment);
                }
            }
        })
        .on_action({
            let weak = weak.cloned();
            move |_: &review::VimG, window, cx| {
                // `g` inside a text input is text, not vim's prefix.
                if text_input_focused(window) {
                    cx.propagate();
                    return;
                }
                // vim's `gg`: a second `g` inside the window jumps the
                // conversation to its top; a stale prefix re-arms
                // instead. The pair's stand lifts the page's handle
                // with it — the jump runs after the lease ends.
                let stand = entity::with_weak(weak.as_ref(), cx, |this, cx| {
                    let _guard = root_guard::RootUpdateGuard::new();
                    let pair = this
                        .vim_g_pending
                        .is_some_and(|at| at.elapsed() < VIM_G_WINDOW);
                    if pair {
                        this.vim_g_pending = None;
                    } else {
                        this.vim_g_pending = Some(std::time::Instant::now());
                    }
                    (pair, this.current_page::<ReviewScreen>(cx))
                });
                if let Some((true, Some(review))) = stand {
                    review.update(cx, ReviewScreen::go_to_first_comment);
                }
            }
        })
        .on_action({
            let weak = weak.cloned();
            move |_: &review::NextTab, window, cx| {
                // A chord, not a character: no text input claims
                // Ctrl+Tab, so the cycle stands up from wherever the
                // caret is — and only the review page carries tabs.
                let review = entity::with_weak(weak.as_ref(), cx, |this, cx| {
                    let _guard = root_guard::RootUpdateGuard::new();
                    this.current_page::<ReviewScreen>(cx)
                })
                .flatten();
                if let Some(review) = review {
                    review.update(cx, |review, cx| review.cycle_review_tab(window, cx));
                }
            }
        })
    }

    /// The diff viewer's window actions: the running split's cancel,
    /// the find bar, and the change jumps — the same plain-closure
    /// shape [`window_actions`] keeps, grouped apart so both stay
    /// under the line limit.
    fn diff_window_actions(root: gpui_kit::Div, weak: Option<&WeakEntity<Self>>) -> gpui_kit::Div {
        root.on_action({
            let weak = weak.cloned();
            move |_: &review::CancelSplit, window, cx| {
                // ESC inside a text input is the input's furniture first:
                // its own Escape handling (blur, clear, dismiss) owns the
                // stroke — the same discipline the `/` and `n`/`p`
                // bindings keep.
                if text_input_focused(window) {
                    cx.propagate();
                    return;
                }
                // A running split answers the cancel: the worker aborts
                // the dispatch's future and the page goes home to the
                // project. The loading check and the screen's handle
                // come out of the root's update together — the cancel's
                // trip home writes the hover card down and refreshes the
                // branches through the root's handle, so the root must
                // not stand leased for the cancel itself.
                let loading = entity::with_weak(weak.as_ref(), cx, |this, cx| {
                    let _guard = root_guard::RootUpdateGuard::new();
                    this.current_page::<ReviewScreen>(cx)
                        .filter(|review| review.read(cx).loading)
                });
                match loading.flatten() {
                    // At depth zero: the trip home takes the normal
                    // course through the screens' handles.
                    Some(review) => review.update(cx, ReviewScreen::cancel_split),
                    // Nothing took it — no loading review under the
                    // dispatch, or the root itself gone: the escape
                    // bindings with lower precedence (a dialog's own
                    // close-on-escape) still get their turn.
                    None => cx.propagate(),
                }
            }
        })
        .on_action({
            let weak = weak.cloned();
            move |_: &review::FindInDiff, window, cx| {
                // Ctrl/Cmd+F opens the diff viewer's find bar — the binding
                // is global like `/`, the root only knows which page is on
                // top.
                entity::with_weak(weak.as_ref(), cx, |this, cx| {
                    let _guard = root_guard::RootUpdateGuard::new();
                    if let Some(review) = this.current_page::<ReviewScreen>(cx) {
                        review.update(cx, |review, cx| review.start_find(window, cx));
                    }
                });
            }
        })
        .on_action({
            let weak = weak.cloned();
            move |_: &review::NextChange, window, cx| {
                // `n` inside a text input is text, not a jump.
                if text_input_focused(window) {
                    cx.propagate();
                    return;
                }
                entity::with_weak(weak.as_ref(), cx, |this, cx| {
                    let _guard = root_guard::RootUpdateGuard::new();
                    if let Some(review) = this.current_page::<ReviewScreen>(cx) {
                        review.update(cx, ReviewScreen::jump_to_next_change);
                    }
                });
            }
        })
        .on_action({
            let weak = weak.cloned();
            move |_: &review::PreviousChange, window, cx| {
                // `p` inside a text input is text, not a jump.
                if text_input_focused(window) {
                    cx.propagate();
                    return;
                }
                entity::with_weak(weak.as_ref(), cx, |this, cx| {
                    let _guard = root_guard::RootUpdateGuard::new();
                    if let Some(review) = this.current_page::<ReviewScreen>(cx) {
                        review.update(cx, ReviewScreen::jump_to_previous_change);
                    }
                });
            }
        })
    }
}

/// Run the palette entry the confirmed index path stands on: the
/// root's navigation, off the layout the palette built — `section`
/// picks the group, `row` the entry within it. The window rides the
/// confirm: the tab switch drops the list's selection through it, the
/// same window the tab bar's click carries.
fn run_palette_command(
    weak: &WeakEntity<RediffApp>,
    layout: &[Vec<PaletteCommand>],
    index: &IndexPath,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(commands) = layout.get(index.section) else {
        return;
    };
    let Some(command) = commands.get(index.row) else {
        return;
    };
    let Some(app) = weak.upgrade() else {
        return;
    };
    // Each arm's root update stands the re-entrancy wire up for its
    // own duration (`crate::root_guard`) — scoped to the update: the
    // StageAll arm runs its screen call after the root's update ends,
    // at depth zero, where the review's read of the root's diff mode
    // takes the normal course.
    match *command {
        PaletteCommand::GotoProjects => {
            let _guard = root_guard::RootUpdateGuard::new();
            app.update(cx, RediffApp::goto_projects);
        }
        PaletteCommand::GotoSettings => {
            let _guard = root_guard::RootUpdateGuard::new();
            app.update(cx, RediffApp::goto_settings);
        }
        PaletteCommand::OpenNewProject => RediffApp::open_folder_dialog(weak, cx),
        PaletteCommand::SettingsPage(page_ix) => {
            let _guard = root_guard::RootUpdateGuard::new();
            app.update(cx, move |app, cx| {
                let settings = app.settings.clone();
                settings.update(cx, |screen, cx| screen.select_page(page_ix, cx));
                app.goto_settings(cx);
            });
        }
        PaletteCommand::ShowTab(tab) => {
            let _guard = root_guard::RootUpdateGuard::new();
            app.update(cx, move |app, cx| {
                // Stand the project up when it is not on top already…
                if app.current_page::<ProjectScreen>(cx).is_none() {
                    app.goto_project(cx);
                }
                // …and switch its picker to the tab.
                if let Some(project) = app.current_project.clone() {
                    project.update(cx, |screen, cx| {
                        screen.set_active_tab(tab, window, cx);
                    });
                }
            });
        }
        PaletteCommand::StageAll => {
            // Stand the project up when it is not on top already — the
            // staged review rising is the visible answer — and take
            // its handle out of the root's update.
            let project = {
                let _guard = root_guard::RootUpdateGuard::new();
                app.update(cx, |app, cx| {
                    if app.current_page::<ProjectScreen>(cx).is_none() {
                        app.goto_project(cx);
                    }
                    app.current_project.clone()
                })
            };
            // …and run the entry at depth zero: with nothing left to
            // stage the review rises right here, and it reads the
            // root's diff mode through the root's handle — a read the
            // root, standing updated, cannot take.
            if let Some(project) = project {
                project.update(cx, ProjectScreen::stage_all_and_open_review);
            }
        }
    }
}

/// Which screen a captured arrow/Enter drives, if any. The focused
/// search's own screen first — typing filtered its list, so the arrows
/// walk the filtered rows. Failing that, while no input holds focus (the
/// root handle does, or nothing does), the current page's list
/// directly: the arrows walk it with nothing typed.
enum NavTarget {
    Recent(Entity<RecentScreen>),
    Project(Entity<ProjectScreen>),
    Review(Entity<ReviewScreen>),
    None,
}

fn nav_target(
    recent: Option<&Entity<RecentScreen>>,
    project: Option<&Entity<ProjectScreen>>,
    review: Option<&Entity<ReviewScreen>>,
    root_focus: &FocusHandle,
    window: &Window,
    cx: &App,
) -> NavTarget {
    if let Some(recent) = recent
        && search_focused(&recent.read(cx).search, window, cx)
    {
        return NavTarget::Recent(recent.clone());
    }
    if let Some(project) = project
        && search_focused(&project.read(cx).search, window, cx)
    {
        return NavTarget::Project(project.clone());
    }
    if let Some(review) = review
        && review
            .read(cx)
            .search
            .as_ref()
            .is_some_and(|search| search_focused(search, window, cx))
    {
        return NavTarget::Review(review.clone());
    }
    // No input holds focus: the root handle does, or nothing does (a
    // click on empty space may leave none) — either way no input claims
    // the arrows, and the current page's list takes them.
    let idle = window
        .focused(cx)
        .is_none_or(|focused| focused == *root_focus);
    if idle {
        if let Some(recent) = recent {
            return NavTarget::Recent(recent.clone());
        }
        if let Some(project) = project {
            return NavTarget::Project(project.clone());
        }
        if let Some(review) = review {
            return NavTarget::Review(review.clone());
        }
    }
    NavTarget::None
}

/// Queue a toast from anywhere holding the root's weak handle — the
/// screens' handlers live outside a render and have no window. The
/// upgrade hands the root its own context, so the queue-then-render
/// pairing holds here too.
pub fn toast(
    weak: Option<&WeakEntity<RediffApp>>,
    toast: Toast,
    message: impl Into<String>,
    cx: &mut impl AppContext,
) {
    let message = message.into();
    entity::with_weak(weak, cx, |app, cx| app.notify(toast, message, cx));
}

/// Set or clear a status-bar entry from anywhere holding the root's
/// weak handle — the sibling of [`toast`]: a screen reports what it is
/// busy with, and the bar at the window's bottom shows it until the
/// work ends.
pub fn busy(
    weak: Option<&WeakEntity<RediffApp>>,
    key: &str,
    text: Option<&str>,
    cx: &mut impl AppContext,
) {
    entity::with_weak(weak, cx, |app, cx| app.set_busy(key, text, cx));
}

/// Raise the hover docs card at the mouse's spot — the review page's
/// hover watcher rides it, replacing whatever card stood. The root
/// renders the card; the page itself stays out of the way.
pub fn show_hover_card(
    weak: Option<&WeakEntity<RediffApp>>,
    docs: HoverDocs,
    anchor: gpui_kit::Point<gpui_kit::Pixels>,
    cx: &mut impl AppContext,
) {
    entity::with_weak(weak, cx, |app, cx| {
        app.hover_card = Some(HoverCard { docs, anchor });
        cx.notify();
    });
}

/// Lower the hover docs card — the pointer left the text and the card's
/// reach, the modifier let go, or the review page went away. A card that
/// does not stand is no news.
pub fn clear_hover_card(weak: Option<&WeakEntity<RediffApp>>, cx: &mut impl AppContext) {
    entity::with_weak(weak, cx, |app, cx| {
        if app.hover_card.take().is_some() {
            app.hover_card_size = None;
            app.hover_card_region = None;
            cx.notify();
        }
    });
}

/// Whether the standing card holds the pointer at `point`: inside the
/// card's keep-open region — the reach from the gesture's word to the
/// card as it stands, the travel between them included. The review's
/// hover watcher asks before it stands anything down: a pointer resting
/// over the card is reading, not gesturing — the card stands until the
/// pointer leaves the reach, and the word rules take over from there.
pub fn hover_card_holds(
    weak: Option<&WeakEntity<RediffApp>>,
    point: gpui_kit::Point<gpui_kit::Pixels>,
    cx: &mut impl AppContext,
) -> bool {
    entity::with_weak(weak, cx, |app, _| {
        app.hover_card_region
            .is_some_and(|region| region.contains(&point))
    })
    .unwrap_or(false)
}

/// Whether the window's focus is in `search` — the only state in which
/// the root's arrow/Enter capture may take those keys off the input.
fn search_focused(
    search: &Entity<gpui_kit::component::input::InputState>,
    window: &Window,
    cx: &App,
) -> bool {
    window.focused(cx) == Some(search.read(cx).focus_handle(cx))
}

/// Whether a text input holds the caret: every text element registers
/// the `Input` key context, so its presence in the focused element's
/// context chain means a caret is typing somewhere. The bare-character
/// bindings (`/`, `n`, `p`) consult it: on Linux a matching binding
/// consumes the keystroke — the character only reaches the input when
/// the event still propagates — so their handlers let it propagate
/// instead of eating it while a text input is focused.
fn text_input_focused(window: &Window) -> bool {
    window
        .context_stack()
        .iter()
        .any(|context| context.primary().is_some_and(|entry| entry.key == "Input"))
}

impl Render for RediffApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The root stands leased for its own render: the re-entrancy
        // guard stands up for the body — a screen handle reached from
        // here would trip the wire (`crate::root_guard`). The child
        // pages render in the traversal after this body returns,
        // outside the lease — their own reads of the root take the
        // normal course.
        let _guard = root_guard::RootUpdateGuard::new();

        // Drain queued notifications (worker replies land without a
        // Window).
        while let Some(note) = self.notifications.pop_front() {
            window.push_notification(note, cx);
        }

        // A project open is in flight: loading takes the whole content
        // area over the stack. The sidebar hides too — its navigation
        // would mutate the covered stack, and the completed open replaces
        // it anyway. The topbar stays on every screen, but `topbar_search`
        // withholds the search while opening: the covered page's search
        // would filter a list nobody can see, so the bar is brand alone.
        let stack = self.stack.clone();
        let topbar = ui::topbar::render(self.topbar_search(cx).as_ref(), cx);
        let sidebar = if self.opening.is_some() {
            None
        } else {
            let project_open = self.current_project.is_some();
            self.sidebar_page(cx)
                .map(|page| ui::sidebar::render(self.weak.as_ref(), page, project_open, cx))
        };

        // While a project open is in flight the covered pages take no
        // list keys: the loading pane hides whatever list they hold.
        let (nav_recent, nav_project, nav_review) = if self.opening.is_some() {
            (None, None, None)
        } else {
            (
                self.current_page::<RecentScreen>(cx),
                self.current_page::<ProjectScreen>(cx),
                self.current_page::<ReviewScreen>(cx),
            )
        };
        let root = Self::capture_search_keys(
            v_flex()
                .size_full()
                // The theme's background paints the whole window — without it
                // the platform default (white) shows through every unpainted
                // surface.
                .bg(cx.theme().background)
                .track_focus(&self.focus_handle),
            nav_recent.as_ref(),
            nav_project.as_ref(),
            nav_review.as_ref(),
            &self.focus_handle,
        );
        let root = Self::window_actions(root, self.weak.as_ref());
        let root = root.child(topbar).child(
            h_flex()
                .flex_1()
                .min_h_0()
                .when_some(sidebar, gpui_kit::ParentElement::child)
                .child({
                    // The content column fills the row beside the
                    // sidebar — `h_flex` centers its children on the
                    // cross axis, so the height is explicit. Pages
                    // switch on the spot: no transition configured.
                    let column = v_flex().flex_1().min_w_0().h_full();
                    if self.opening.is_some() {
                        column.child(loading_pane(&self.opening_mood, cx))
                    } else {
                        column.child(
                            NavStack::new(&stack)
                                .size_full()
                                .overflow_hidden()
                                .item(|page, _, _| page.into_any_element()),
                        )
                    }
                }),
        );
        // The status bar: the app's footer at the window's bottom,
        // standing on every screen whether work runs or not. While
        // something is busy the bar carries it — a GitHub request, a
        // language server's start, a download, a publish — one entry
        // per activity, spinner and all; idle, it stands quiet. The
        // bar's left region stands always — the bar's own stand — and
        // the entries ride it while work does.
        let busy_line = (!self.busy.is_empty()).then(|| {
            self.busy
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>()
                .join("  ·  ")
        });
        let root = root.child(
            StatusBar::new().left(
                h_flex()
                    .debug_selector(|| "status-bar".to_owned())
                    // The region's stand is fixed: the entries
                    // arrive and leave without the bar jumping under
                    // them — idle, it holds the height the busy
                    // content would take.
                    .h(rems(1.25))
                    .gap_2()
                    .items_center()
                    .when_some(busy_line, |this, line| {
                        this.child(Spinner::new().with_size(Size::Small)).child(
                            div()
                                .debug_selector(|| "status-busy".to_owned())
                                .child(line),
                        )
                    }),
            ),
        );
        // The hover docs card rides the root — last, over every page —
        // anchored at the mouse's window coordinates. Deferred so it
        // paints above the component's sheet layer: a card raised
        // inside a peek sheet must stand over the sheet, not under it.
        // The render pairs the card with its keep-open region — the
        // reach that holds it while the pointer travels to it — and
        // lowers both together when no card stands.
        if let Some(card) = self.hover_card.as_ref() {
            let (element, region) = hover_card_element(card, &mut self.hover_card_size, window, cx);
            self.hover_card_region = Some(region);
            let screen = self
                .current_page::<ReviewScreen>(cx)
                .map(|screen| screen.downgrade());
            root.child(
                deferred(HoverCardLayer {
                    element,
                    region,
                    screen,
                    app: self.weak.clone(),
                })
                .with_priority(HOVER_CARD_PRIORITY),
            )
        } else {
            self.hover_card_size = None;
            self.hover_card_region = None;
            root
        }
    }
}

/// The hover card's deferred priority: above everything the component
/// does not defer — the sheet layer among them — and below the dialogs
/// (deferred at 10 + their index) and the notifications (11 + their
/// count): a modal stroke outranks a transient hover hint.
const HOVER_CARD_PRIORITY: usize = 9;

/// The offset the card stands at from the mouse: far enough that the
/// pointer never rests on the card unbidden — a card under the cursor
/// would steal the hover that raised it — close enough to read as
/// belonging to the symbol under the pointer. The pointer may travel
/// to the card all the same: the card's keep-open reach (see
/// [`hover_card_holds`]) holds it once it does.
const HOVER_CARD_OFFSET: gpui_kit::Pixels = gpui_kit::px(16.);
/// The card's width cap: hover docs are prose and signatures; longer
/// lines wrap rather than stretch across the window.
const HOVER_CARD_MAX_WIDTH: gpui_kit::Pixels = gpui_kit::px(460.);
/// The breathing room the card keeps from the window's edges.
const HOVER_CARD_EDGE: gpui_kit::Pixels = gpui_kit::px(8.);
/// The docs' height cap inside the card: a long answer scrolls within
/// the card instead of stretching it — the card stays a card, and every
/// line stays reachable by the pointer.
const HOVER_CARD_BODY_MAX_HEIGHT: gpui_kit::Pixels = gpui_kit::px(360.);
/// The card's worst-case stand — body cap, wash, and border — for the
/// bottom-edge clamp: a raised card never reaches past it, whatever
/// the docs hold.
const HOVER_CARD_MAX_HEIGHT: f32 = 386.;
/// The reach around the card's keep-open region: the slop that lets a
/// pointer travel to the card and settle inside it without the edges
/// of the reach deciding the card's fate on their own.
const HOVER_CARD_REACH: gpui_kit::Pixels = gpui_kit::px(16.);

/// The hover docs card: the docs beside the mouse, popover-washed like
/// the copy bubble, clamped inside the window so a hover near an edge
/// still shows the answer. The render pairs it with its keep-open
/// region — the reach that holds the card while the pointer travels
/// from the word to it and rests inside ([`hover_card_holds`]).
fn hover_card_element(
    card: &HoverCard,
    size_cache: &mut Option<gpui_kit::Size<gpui_kit::Pixels>>,
    window: &mut Window,
    cx: &mut Context<RediffApp>,
) -> (gpui_kit::AnyElement, gpui_kit::Bounds<gpui_kit::Pixels>) {
    let bounds = window.bounds().size;
    let max_left = (bounds.width - HOVER_CARD_MAX_WIDTH - HOVER_CARD_EDGE).max(HOVER_CARD_EDGE);
    let max_top = (bounds.height - gpui_kit::px(HOVER_CARD_MAX_HEIGHT) - HOVER_CARD_EDGE)
        .max(HOVER_CARD_EDGE);
    let left = (card.anchor.x + HOVER_CARD_OFFSET).min(max_left);
    let top = (card.anchor.y + HOVER_CARD_OFFSET).min(max_top);
    // The card's stand as it measures, taken once per raise: the docs
    // stand still while the card does, so the first render's
    // measurement serves every redraw after it.
    let size = if let Some(size) = size_cache {
        *size
    } else {
        let size = measure_hover_card(&card.docs, window, cx);
        *size_cache = Some(size);
        size
    };
    let region = keep_open_region(card.anchor, gpui_kit::point(left, top), size);
    let element = div()
        .debug_selector(|| "hover-card".to_owned())
        .absolute()
        .left(left)
        .top(top)
        .max_w(HOVER_CARD_MAX_WIDTH)
        // The card shields what stands behind it: the diff's scroll and
        // hover listeners gate on their hitbox entering the hit test,
        // and an occluding hitbox ends that walk. The wheel over the
        // card therefore scrolls the card and never the diff beneath,
        // and the pointer resting here reads the docs instead of
        // gesturing at the text they cover.
        .occlude()
        .bg(cx.theme().popover)
        .text_color(cx.theme().popover_foreground)
        .border_1()
        .border_color(cx.theme().border)
        .rounded(cx.theme().radius)
        .p_3()
        .child(hover_docs_body(&card.docs))
        .into_any_element();
    (element, region)
}

/// The card's stand as it will measure: the docs laid out at the
/// card's width cap, wrapped and capped to the body's height, with the
/// wash of padding and border added around them. Two measuring passes,
/// once per raise — so the keep-open region holds the card as it
/// stands, not as it could.
fn measure_hover_card(
    docs: &HoverDocs,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Size<gpui_kit::Pixels> {
    // The wash the card adds around the body: its padding and border.
    let wash = gpui_kit::px(26.);
    let body_max_width = (HOVER_CARD_MAX_WIDTH - wash).max(gpui_kit::px(0.));
    // The body's natural width, unwrapped: the card shrinks to short
    // answers and wraps long ones at its cap.
    let width = hover_docs_body(docs)
        .layout_as_root(
            gpui_kit::size(
                gpui_kit::AvailableSpace::MaxContent,
                gpui_kit::AvailableSpace::MaxContent,
            ),
            window,
            cx,
        )
        .width
        .ceil()
        .max(gpui_kit::px(1.))
        .min(body_max_width);
    // The body's height at that width — wrapped, capped by the scroll.
    let height = div()
        .w(width)
        .child(hover_docs_body(docs))
        .into_any_element()
        .layout_as_root(
            gpui_kit::size(
                gpui_kit::AvailableSpace::Definite(width),
                gpui_kit::AvailableSpace::MaxContent,
            ),
            window,
            cx,
        )
        .height
        .min(HOVER_CARD_BODY_MAX_HEIGHT);
    gpui_kit::Size::new(width + wash, height + wash)
}

/// The card's keep-open region: the reach around the travel from the
/// gesture's word — the anchor's spot — to the card as it stands, and
/// the card itself. The pointer anywhere inside holds the card up;
/// outside it, the word rules take over again.
fn keep_open_region(
    anchor: gpui_kit::Point<gpui_kit::Pixels>,
    origin: gpui_kit::Point<gpui_kit::Pixels>,
    size: gpui_kit::Size<gpui_kit::Pixels>,
) -> gpui_kit::Bounds<gpui_kit::Pixels> {
    let travel = gpui_kit::Bounds::new(anchor, gpui_kit::Size::default());
    let card = gpui_kit::Bounds::new(origin, size);
    let region = travel.union(&card);
    gpui_kit::Bounds::new(
        gpui_kit::point(
            region.origin.x - HOVER_CARD_REACH,
            region.origin.y - HOVER_CARD_REACH,
        ),
        gpui_kit::Size::new(
            region.size.width + HOVER_CARD_REACH * 2.,
            region.size.height + HOVER_CARD_REACH * 2.,
        ),
    )
}

/// The card's paint-side companion. The card rides the root's deferred
/// layer, but the diff's hover watcher hears only when the pointer's
/// word or the modifiers change — a pointer that leaves the card's
/// reach over bare text would leave the card standing on nothing. The
/// layer registers window-level listeners for the frame it paints in:
/// the pointer outside the reach, or out of the window altogether,
/// stands the gesture down — the way the reach holds it while the
/// pointer travels in.
struct HoverCardLayer {
    element: gpui_kit::AnyElement,
    region: gpui_kit::Bounds<gpui_kit::Pixels>,
    /// The screen that raised the card, while it lives — the stand-down
    /// rides it, the underline and the query in flight with it.
    screen: Option<WeakEntity<ReviewScreen>>,
    /// The root, for the card-alone close once the screen is gone.
    app: Option<WeakEntity<RediffApp>>,
}

impl Element for HoverCardLayer {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<gpui_kit::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&gpui_kit::GlobalElementId>,
        _: Option<&gpui_kit::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (gpui_kit::LayoutId, Self::RequestLayoutState) {
        let layout_id = self.element.request_layout(window, cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&gpui_kit::GlobalElementId>,
        _: Option<&gpui_kit::InspectorElementId>,
        _: gpui_kit::Bounds<gpui_kit::Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.element.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&gpui_kit::GlobalElementId>,
        _: Option<&gpui_kit::InspectorElementId>,
        _: gpui_kit::Bounds<gpui_kit::Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.element.paint(window, cx);
        let region = self.region;
        // The pointer outside the reach has left the gesture: the card
        // stands down with it. The word rules wait until it returns.
        let screen = self.screen.clone();
        let app = self.app.clone();
        window.on_mouse_event(move |event: &gpui_kit::MouseMoveEvent, phase, _, cx| {
            if phase.bubble() && !region.contains(&event.position) {
                hover_card_close(screen.as_ref(), app.as_ref(), cx);
            }
        });
        // So does the pointer leaving the window — no move inside it
        // follows, and the card would stand on nothing.
        let screen = self.screen.clone();
        let app = self.app.clone();
        window.on_mouse_event(move |_event: &gpui_kit::MouseExitEvent, _phase, _, cx| {
            hover_card_close(screen.as_ref(), app.as_ref(), cx);
        });
    }
}

/// The card's close: the gesture has left its reach — the stand-down
/// rides the screen that raised the card while it lives, the underline
/// and the query in flight with it, and the card stands alone once it
/// does not.
fn hover_card_close(
    screen: Option<&WeakEntity<ReviewScreen>>,
    app: Option<&WeakEntity<RediffApp>>,
    cx: &mut App,
) {
    let stood_down = entity::with_weak(screen, cx, ReviewScreen::hover_stand_down);
    if stood_down.is_none() {
        clear_hover_card(app, cx);
    }
}

/// The docs inside the card, in a scroll that owns the wheel: a long
/// answer scrolls within the card instead of stretching it — every
/// line stays reachable by the pointer — and a scroll that fits stays
/// put rather than driving the diff beneath. A markdown answer rides
/// the rich text view: headings stand over the prose, emphasis and
/// inline code render as written, fenced blocks take the app's syntax
/// highlighter, and lists keep their markers — the installed component
/// defaults wash the view in the surface's text color. A plain answer
/// stands verbatim, line for line: its asterisks are the author's, not
/// markup.
fn hover_docs_body(docs: &HoverDocs) -> gpui_kit::AnyElement {
    let body = if docs.markdown {
        TextView::markdown("hover-docs", docs.text.as_str())
            .selectable(false)
            .text_sm()
            .into_any_element()
    } else {
        v_flex()
            .gap_1()
            .children(
                docs.text
                    .lines()
                    .map(|line| div().text_sm().child(line.to_owned())),
            )
            .into_any_element()
    };
    div()
        .debug_selector(|| "hover-body-scroll".to_owned())
        .max_h(HOVER_CARD_BODY_MAX_HEIGHT)
        .overflow_y_scrollbar()
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .child(body)
        .into_any_element()
}

/// An open phase as the status bar's line reads it.
const fn open_progress_line(phase: &worker::OpenProgress) -> &'static str {
    match phase {
        worker::OpenProgress::ReadingProject => "Reading the project…",
        worker::OpenProgress::MaterializingWorktree => "Creating the review worktree…",
        worker::OpenProgress::CleaningUpPreviousSession => "Cleaning up the previous session…",
    }
}

/// The centered loading pane: spinner + a fun line — the status bar
/// carries what actually runs; the pane stands on the mood.
fn loading_pane(mood: &str, cx: &Context<RediffApp>) -> impl IntoElement {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_3()
        .child(Spinner::new())
        .child(
            div()
                .text_color(cx.theme().muted_foreground)
                .child(mood.to_owned()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::KeyBinding;

    fn settle(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
    }

    /// Run the executor until `cond` holds, reporting whether it did: a
    /// worker's answer arrives from its own thread, and no single park
    /// is guaranteed to catch the wake-up it triggers.
    fn wait_for(
        cx: &mut gpui_kit::VisualTestContext,
        mut cond: impl FnMut(&mut gpui_kit::VisualTestContext) -> bool,
    ) -> bool {
        for _ in 0..200 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
            if cond(cx) {
                return true;
            }
        }
        false
    }

    /// The `/` binding focuses the topbar search of the page on top:
    /// after the keystroke the window's focus must be the Recent
    /// screen's search input.
    #[gpui_kit::test]
    fn slash_focuses_the_topbar_search(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            cx.bind_keys([
                KeyBinding::new("ctrl-q", Quit, None),
                KeyBinding::new("/", FocusSearch, None),
            ]);
        });
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak, window, cx));
        });
        // The startup gate (an incomplete LLM config) would hold the
        // app on Settings, which has no topbar search: lift it and
        // land on Recent, the way a configured startup does.
        cx.update(|_window, cx| {
            app.update(cx, |app, _cx| app.gate_blocking = false);
            if app.read(cx).current_page::<RecentScreen>(cx).is_none() {
                let recent = app.read(cx).recent.clone();
                let stack = app.read(cx).stack.clone();
                stack.update(cx, |stack, cx| {
                    stack.push(recent, NavMotion::Immediate, cx);
                });
            }
        });
        settle(cx);
        cx.simulate_keystrokes("/");
        settle(cx);
        let focused_on_search = cx.update(|window, cx| {
            let expected = app
                .read(cx)
                .recent
                .read(cx)
                .search
                .read(cx)
                .focus_handle(cx);
            window.focused(cx) == Some(expected)
        });
        assert!(
            focused_on_search,
            "pressing / should focus the topbar search"
        );
    }

    /// The keyboard-open flow: the recent search holds focus when a page
    /// replacement takes its input out of the tree. Focus must come back
    /// to the root instead of lingering on the vanished input — a stale
    /// handle swallows the next page's keys (the branch view's `/`,
    /// arrows and typing all die against it). Settings stands in for a
    /// project open: it has no topbar, so pushing it unmounts the recent
    /// search exactly the way the opening flow does.
    #[gpui_kit::test]
    fn focus_returns_to_the_root_when_the_focused_input_leaves_the_tree(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak, window, cx));
        });
        // Lift the gate and land on Recent, as the slash test does.
        cx.update(|_window, cx| {
            app.update(cx, |app, _cx| app.gate_blocking = false);
            if app.read(cx).current_page::<RecentScreen>(cx).is_none() {
                let recent = app.read(cx).recent.clone();
                let stack = app.read(cx).stack.clone();
                stack.update(cx, |stack, cx| {
                    stack.push(recent, NavMotion::Immediate, cx);
                });
            }
        });
        settle(cx);
        // The recent search takes focus, the way `/` or a click would.
        let recent = cx.update(|_window, cx| app.read(cx).recent.clone());
        cx.update(|window, cx| {
            recent.update(cx, |screen, cx| screen.focus_search(window, cx));
        });
        settle(cx);
        let search_focus = cx.update(|_window, cx| {
            app.read(cx)
                .recent
                .read(cx)
                .search
                .read(cx)
                .focus_handle(cx)
        });
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(search_focus.clone()),
            "the search input holds focus before the swap"
        );

        // Settings has no search: pushing it unmounts the recent search
        // with the focus still on it.
        app.update(cx, RediffApp::goto_settings);
        settle(cx);

        let focused = cx.update(|window, cx| window.focused(cx));
        let root_focus = cx.update(|_window, cx| app.read(cx).focus_handle.clone());
        assert_ne!(
            focused,
            Some(search_focus),
            "focus must not linger on the removed search input"
        );
        assert_eq!(
            focused,
            Some(root_focus),
            "the root takes the focus back when nothing holds it"
        );
    }

    /// The topbar is window chrome, not page furniture: it renders on
    /// every screen. Recent carries a search in it; Settings does not, so
    /// there the bar is brand alone — but the bar itself persists.
    #[gpui_kit::test]
    fn the_topbar_persists_across_screens(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak, window, cx));
        });
        // Lift the gate and land on Recent, as the slash test does.
        cx.update(|_window, cx| {
            app.update(cx, |app, _cx| app.gate_blocking = false);
            if app.read(cx).current_page::<RecentScreen>(cx).is_none() {
                let recent = app.read(cx).recent.clone();
                let stack = app.read(cx).stack.clone();
                stack.update(cx, |stack, cx| {
                    stack.push(recent, NavMotion::Immediate, cx);
                });
            }
        });
        settle(cx);
        assert!(
            cx.debug_bounds("topbar").is_some(),
            "the topbar renders on the Recent screen"
        );

        // Settings has no search, but the bar must not disappear with it.
        app.update(cx, RediffApp::goto_settings);
        settle(cx);
        assert!(
            cx.debug_bounds("topbar").is_some(),
            "the topbar persists on Settings (brand alone, no search)"
        );
    }

    /// The Recent screen's keyboard selection, as the tests see it.
    fn selected_index(
        app: &Entity<RediffApp>,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> Option<usize> {
        cx.update(|_window, cx| app.read(cx).recent.read(cx).selected_index())
    }

    /// Arrow keys drive the recent list with nothing typed: the root
    /// handle holds focus (the startup default), and Down/Up/Enter still
    /// reach the screen's navigation. The complaint this guards: arrows
    /// used to work only once a search had focus.
    #[gpui_kit::test]
    fn arrow_keys_navigate_the_recent_list_without_searching(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            cx.bind_keys([
                KeyBinding::new("down", MoveDown, None),
                KeyBinding::new("up", MoveUp, None),
                KeyBinding::new(
                    "enter",
                    Enter {
                        secondary: false,
                        shift: false,
                    },
                    None,
                ),
            ]);
        });
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let weak = app.downgrade();

        // Seed the recents with two real directories — the store drops
        // anything that is not a directory at load. The first is a git
        // repository: Enter's open then succeeds instead of toasting an
        // error, and a bare test window carries no component state for a
        // toast to land in.
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = crate::testutil::repo_with_branches();
        std::fs::create_dir(dir.path().join("alpha")).expect("dir");
        let store_path = dir.path().join("recent.json");
        std::fs::write(
            &store_path,
            serde_json::to_string(&crate::recent::RecentFile {
                entries: vec![repo.path().to_path_buf(), dir.path().join("alpha")],
            })
            .expect("serializes"),
        )
        .expect("writes");
        let store = crate::recent::RecentStore::load_at(&store_path);

        // The seeded screen stands in for the machine's own recents.
        cx.update(|window, cx| {
            let seeded = cx.new(|cx| RecentScreen::new_with_store(store, window, cx));
            app.update(cx, |app, cx| {
                app.recent = seeded;
                app.initialize(weak, window, cx);
            });
        });
        // Lift the gate and land on Recent, as the slash test does.
        cx.update(|_window, cx| {
            app.update(cx, |app, _cx| app.gate_blocking = false);
            if app.read(cx).current_page::<RecentScreen>(cx).is_none() {
                let recent = app.read(cx).recent.clone();
                let stack = app.read(cx).stack.clone();
                stack.update(cx, |stack, cx| {
                    stack.push(recent, NavMotion::Immediate, cx);
                });
            }
        });
        settle(cx);

        // The root handle holds focus — nothing was clicked, nothing
        // typed. Down lands on the first row, Down again steps, Up walks
        // back.
        cx.simulate_keystrokes("down");
        settle(cx);
        assert_eq!(
            selected_index(&app, cx),
            Some(0),
            "Down with no selection lands on the first row"
        );
        cx.simulate_keystrokes("down");
        settle(cx);
        assert_eq!(selected_index(&app, cx), Some(1), "Down steps a row");
        cx.simulate_keystrokes("up");
        settle(cx);
        assert_eq!(selected_index(&app, cx), Some(0), "Up walks back");

        // The open rides the review worker — a real thread whose reply
        // wakes the awaiting task from there. The test scheduler takes
        // such a wake as non-determinism unless parking stands allowed
        // (the project's fetch test and the peek tests stand it the
        // same way): without it the reply panics the scheduler whenever
        // it lands — inside the test's window or late after it.
        cx.cx.dispatcher.allow_parking();
        // Enter confirms the selection: the open kicks off — either the
        // loading state is up or the project page has already landed,
        // the worker's reply racing the assertion. Both prove the
        // keystroke routed; neither proves nothing (an unrouted Enter
        // leaves Recent on the stack with no open in flight).
        cx.simulate_keystrokes("enter");
        let opened = cx.update(|_window, cx| {
            app.read(cx).opening.is_some()
                || app.read(cx).current_page::<ProjectScreen>(cx).is_some()
        });
        assert!(opened, "Enter confirms the selection and opens the project");
    }

    /// ESC gives the search back to the window: while the topbar search
    /// holds focus it swallows the page's keys; Escape must return them
    /// to the root instead of trapping the cursor in the input.
    #[gpui_kit::test]
    fn escape_blurs_the_topbar_search(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            cx.bind_keys([KeyBinding::new("/", FocusSearch, None)]);
        });
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak, window, cx));
        });
        // Lift the gate and land on Recent, as the slash test does.
        cx.update(|_window, cx| {
            app.update(cx, |app, _cx| app.gate_blocking = false);
            if app.read(cx).current_page::<RecentScreen>(cx).is_none() {
                let recent = app.read(cx).recent.clone();
                let stack = app.read(cx).stack.clone();
                stack.update(cx, |stack, cx| {
                    stack.push(recent, NavMotion::Immediate, cx);
                });
            }
        });
        settle(cx);
        cx.simulate_keystrokes("/");
        settle(cx);
        let search_focus = cx.update(|_window, cx| {
            app.read(cx)
                .recent
                .read(cx)
                .search
                .read(cx)
                .focus_handle(cx)
        });
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(search_focus),
            "the search holds focus after `/`"
        );

        cx.simulate_keystrokes("escape");
        settle(cx);
        let root_focus = cx.update(|_window, cx| app.read(cx).focus_handle.clone());
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(root_focus),
            "Escape returns the focus to the root"
        );
    }

    /// Bare-character bindings must not eat characters from a focused
    /// text input: with the bindings main.rs registers, `n` and `/`
    /// typed into the topbar search land in it — the jump and focus
    /// actions stay silent while a caret is in an input.
    #[gpui_kit::test]
    fn bare_character_bindings_stay_out_of_text_inputs(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            cx.bind_keys([
                KeyBinding::new("/", FocusSearch, None),
                KeyBinding::new("n", review::NextChange, None),
                KeyBinding::new("p", review::PreviousChange, None),
            ]);
        });
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak, window, cx));
        });
        // Lift the gate and land on Recent, as the slash test does.
        cx.update(|_window, cx| {
            app.update(cx, |app, _cx| app.gate_blocking = false);
            if app.read(cx).current_page::<RecentScreen>(cx).is_none() {
                let recent = app.read(cx).recent.clone();
                let stack = app.read(cx).stack.clone();
                stack.update(cx, |stack, cx| {
                    stack.push(recent, NavMotion::Immediate, cx);
                });
            }
        });
        settle(cx);

        // From the root handle `/` focuses the search — no text input
        // holds the caret there.
        cx.simulate_keystrokes("/");
        settle(cx);
        let search_focus = cx.update(|_window, cx| {
            app.read(cx)
                .recent
                .read(cx)
                .search
                .read(cx)
                .focus_handle(cx)
        });
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(search_focus.clone()),
            "`/` from the root focus lands in the search"
        );

        // Inside the input the same characters are text: `n` types
        // instead of jumping, `/` types instead of pulling the focus
        // out of the field.
        cx.simulate_input("n/");
        settle(cx);
        let value = cx.update(|_window, cx| {
            app.read(cx)
                .recent
                .read(cx)
                .search
                .read(cx)
                .value()
                .to_string()
        });
        assert_eq!(value, "n/", "the characters reach the input");
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(search_focus),
            "the focus stays in the search"
        );
    }

    /// Vim's motion keys keep the same discipline: `j`, `k`, and `g`
    /// typed into the topbar search land in it — the conversations'
    /// motions stay silent while a caret is in an input, exactly as
    /// `n` and `p` do.
    #[gpui_kit::test]
    fn vim_keys_stay_out_of_text_inputs(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            cx.bind_keys([
                KeyBinding::new("/", FocusSearch, None),
                KeyBinding::new("j", review::VimDown, None),
                KeyBinding::new("k", review::VimUp, None),
                KeyBinding::new("g", review::VimG, None),
            ]);
        });
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak, window, cx));
        });
        // Lift the gate and land on Recent, as the slash test does.
        cx.update(|_window, cx| {
            app.update(cx, |app, _cx| app.gate_blocking = false);
            if app.read(cx).current_page::<RecentScreen>(cx).is_none() {
                let recent = app.read(cx).recent.clone();
                let stack = app.read(cx).stack.clone();
                stack.update(cx, |stack, cx| {
                    stack.push(recent, NavMotion::Immediate, cx);
                });
            }
        });
        settle(cx);
        // From the root handle `/` focuses the search — no text input
        // holds the caret there yet.
        cx.simulate_keystrokes("/");
        settle(cx);
        // Inside the input the same characters are text: they type
        // instead of stepping, walking, or arming vim's pair.
        cx.simulate_input("jkg");
        settle(cx);
        let value = cx.update(|_window, cx| {
            app.read(cx)
                .recent
                .read(cx)
                .search
                .read(cx)
                .value()
                .to_string()
        });
        assert_eq!(value, "jkg", "the characters reach the input");
        let search_focus = cx.update(|_window, cx| {
            app.read(cx)
                .recent
                .read(cx)
                .search
                .read(cx)
                .focus_handle(cx)
        });
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(search_focus),
            "the focus stays in the search"
        );
    }

    /// Three conversation comments for the root's keyboard test.
    fn root_test_conversation() -> Vec<rediff_core::github::PullRequestComment> {
        vec![
            rediff_core::github::PullRequestComment {
                id: 7,
                author: "Copilot".to_owned(),
                avatar_url: None,
                body: "Summary.".to_owned(),
                created_at: "2026-12-22T23:15:37Z".to_owned(),
            },
            rediff_core::github::PullRequestComment {
                id: 8,
                author: "octo".to_owned(),
                avatar_url: None,
                body: "Looks good.".to_owned(),
                created_at: "2026-12-22T23:20:00Z".to_owned(),
            },
            rediff_core::github::PullRequestComment {
                id: 9,
                author: "octo".to_owned(),
                avatar_url: None,
                body: "Ship it.".to_owned(),
                created_at: "2026-12-22T23:25:00Z".to_owned(),
            },
        ]
    }

    /// A pull-request review over the root's stack with its
    /// conversation landed — the root keyboard test's stage. The split
    /// stands as run, so the tab cycle never dispatches, and the
    /// conversation's tab stands picked by hand — the tabs stand down
    /// for now, the pane riding the picked tab alone.
    fn push_conversation_review(
        app: &Entity<RediffApp>,
        weak: &WeakEntity<RediffApp>,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> Entity<ReviewScreen> {
        let review = cx.update(|window, cx| {
            let worker = crate::worker::spawn();
            let stack = app.read(cx).stack.clone();
            let review = cx.new(|cx| {
                ReviewScreen::new(
                    Some(weak.clone()),
                    stack,
                    window.window_handle(),
                    worker,
                    PathBuf::from("."),
                    crate::worker::ReviewTarget::PullRequest {
                        number: 12,
                        title: "Add a thing".to_owned(),
                        base: "main".to_owned(),
                    },
                    gpui_kit::component::diff::DiffMode::Unified,
                    crate::comments::Reviewer::default(),
                    cx,
                )
            });
            let weak_review = review.downgrade();
            review.update(cx, |review, _| review.set_weak_self(weak_review));
            review.update(cx, |review, _| {
                review.loading = false;
                review.split_started = true;
            });
            // The conversation pane stands only on the picked tab —
            // the tabs stand down for now, so the test picks the tab
            // by hand.
            review.update(cx, |review, cx| {
                review.set_review_tab(review::ReviewTab::Discussion, cx);
            });
            review.update(cx, |review, cx| {
                review.note_discussion_landed(
                    rediff_core::github::PullRequestDiscussion {
                        body: "Fixes the thing.".to_owned(),
                        author: "octo".to_owned(),
                        author_avatar: None,
                        created_at: "2026-12-01T10:00:00Z".to_owned(),
                        comments: root_test_conversation(),
                    },
                    cx,
                );
            });
            review
        });
        cx.update(|_window, cx| {
            let stack = app.read(cx).stack.clone();
            stack.update(cx, |stack, cx| {
                stack.push(review.clone(), NavMotion::Immediate, cx);
            });
        });
        settle(cx);
        review
    }

    /// The root routes the conversation's keys: `j`/`k` step, `G` and
    /// `gg` jump the conversation's ends, and Ctrl+Tab rides the
    /// review page's tab cycle — the bindings dispatched from the root
    /// focus, no input holding the caret. The cycle stands down with
    /// the tabs: it steps nothing, and the conversation keeps the keys.
    #[gpui_kit::test]
    fn the_root_routes_the_conversations_keys(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            cx.bind_keys([
                KeyBinding::new("j", review::VimDown, None),
                KeyBinding::new("k", review::VimUp, None),
                KeyBinding::new("g", review::VimG, None),
                KeyBinding::new("G", review::GoToLastComment, None),
                KeyBinding::new("ctrl-tab", review::NextTab, None),
            ]);
        });
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak.clone(), window, cx));
        });
        // Lift the gate, as the root's keyboard tests do.
        cx.update(|_window, cx| {
            app.update(cx, |app, _cx| app.gate_blocking = false);
        });
        settle(cx);
        let review = push_conversation_review(&app, &weak, cx);
        let selected = |cx: &mut gpui_kit::VisualTestContext| {
            cx.update(|_window, cx| review.read(cx).selected_comment)
        };

        // `j` steps down, `k` walks back.
        cx.simulate_keystrokes("j");
        settle(cx);
        assert_eq!(selected(cx), Some(7), "`j` lands on the first comment");
        cx.simulate_keystrokes("j");
        settle(cx);
        assert_eq!(selected(cx), Some(8), "`j` steps down");
        cx.simulate_keystrokes("k");
        settle(cx);
        assert_eq!(selected(cx), Some(7), "`k` walks back");
        // `G` reaches the bottom…
        cx.simulate_keystrokes("G");
        settle(cx);
        assert_eq!(selected(cx), Some(9), "`G` reaches the last comment");
        // …and `gg` the top.
        cx.simulate_keystrokes("g g");
        settle(cx);
        assert_eq!(selected(cx), Some(7), "`gg` reaches the first comment");
        // Ctrl+Tab's cycle stands down with the tabs: the page carries
        // no tab bar for now, so the key steps nothing — and `j` keeps
        // walking the conversation.
        cx.simulate_keystrokes("ctrl-tab");
        settle(cx);
        cx.simulate_keystrokes("j");
        settle(cx);
        assert_eq!(
            selected(cx),
            Some(8),
            "the cycle stands down — `j` keeps walking the conversation"
        );
    }

    /// A pull-request review target for the status-bar tests: the
    /// shape the picker hands the review page for a request's row.
    fn pr_target_12() -> crate::worker::ReviewTarget {
        crate::worker::ReviewTarget::PullRequest {
            number: 12,
            title: "Add a thing".to_owned(),
            base: "main".to_owned(),
        }
    }

    /// The stage the status-bar busy tests share: a component-rooted
    /// window over the root — the failures' toasts drain through the
    /// root's render, the same wrapper `gpui_kit::open_window`
    /// installs — and a review screen carrying the root's handle over
    /// a repository with no origin: every GitHub job fails at the git
    /// read, before any network, and the failure is the landing the
    /// tests wait for. The tempdir keeps the repo alive; the returned
    /// visual context stands where the window's own does.
    fn status_bar_review_stage(
        cx: &mut gpui_kit::TestAppContext,
        target: crate::worker::ReviewTarget,
    ) -> (
        Entity<RediffApp>,
        Entity<ReviewScreen>,
        tempfile::TempDir,
        &mut gpui_kit::VisualTestContext,
    ) {
        cx.update(gpui_kit::init);
        let app_slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = app_slot.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| RediffApp::new(None, window, cx));
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let app = app_slot.borrow().clone().expect("the root view");
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak.clone(), window, cx));
        });
        settle(cx);
        let repo = crate::testutil::repo_with_branches();
        let review = cx.update(|window, cx| {
            let worker = crate::worker::spawn();
            let stack = app.read(cx).stack.clone();
            let review = cx.new(|cx| {
                ReviewScreen::new(
                    Some(weak.clone()),
                    stack,
                    window.window_handle(),
                    worker,
                    repo.path().to_path_buf(),
                    target,
                    gpui_kit::component::diff::DiffMode::Unified,
                    crate::comments::Reviewer::default(),
                    cx,
                )
            });
            let weak_review = review.downgrade();
            review.update(cx, |review, _| review.set_weak_self(weak_review));
            review
        });
        (app, review, repo, cx)
    }

    /// Whether the status bar carries an entry under `key`.
    fn busy_entry(
        app: &Entity<RediffApp>,
        key: &str,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> bool {
        cx.update(|_window, cx| app.read(cx).busy.iter().any(|(entry, _)| entry == key))
    }

    /// The fetches ride the status bar: the pull-request review's open
    /// sets the discussion's and the reviews' entries synchronously —
    /// while the jobs dispatch — the bar stands on them, and the
    /// fetches' landings carry them all down. The open dispatches the
    /// split beside them — the tabs stand down, the page stands on the
    /// diff — and the split's outcome carries its entry down the same
    /// way.
    #[gpui_kit::test]
    fn the_discussion_fetch_rides_the_status_bar(cx: &mut gpui_kit::TestAppContext) {
        let (app, review, _repo, cx) = status_bar_review_stage(cx, pr_target_12());
        // The open rides the fetches and the split: the entries stand
        // from their starts, set synchronously while the jobs dispatch
        // — and the bar stands on them.
        cx.update(|_window, cx| {
            review.update(cx, |review, cx| {
                assert!(review.start(cx), "the open stands");
            });
        });
        assert!(
            busy_entry(&app, BUSY_DISCUSSION, cx),
            "the discussion fetch's start stands the status bar's entry"
        );
        assert!(
            busy_entry(&app, BUSY_REVIEWS, cx),
            "the reviews fetch rides the open too"
        );
        assert!(
            busy_entry(&app, BUSY_SPLIT, cx),
            "the open's split rides the bar too — the tabs stand down"
        );
        assert!(
            cx.debug_bounds("status-busy").is_some(),
            "the bar stands on the entries"
        );
        // The landings carry the entries — and the bar with them —
        // down: the worker's answers arrive from their own thread,
        // parking stands allowed for the wakes the replies trigger.
        cx.cx.dispatcher.allow_parking();
        assert!(
            wait_for(cx, |cx| !busy_entry(&app, BUSY_DISCUSSION, cx)),
            "the discussion fetch's landing carries its entry down"
        );
        assert!(
            wait_for(cx, |cx| !busy_entry(&app, BUSY_REVIEWS, cx)),
            "the reviews fetch's landing carries its entry down"
        );
        assert!(
            wait_for(cx, |cx| !busy_entry(&app, BUSY_SPLIT, cx)),
            "the split's outcome carries its entry down"
        );
        assert!(
            cx.debug_bounds("status-busy").is_none(),
            "the busy text vanishes with its last entry"
        );
    }

    /// The split rides the status bar: the review's dispatch sets the
    /// entry synchronously — the dispatch's first word — and the
    /// outcome carries it down, however the split ended. The open
    /// dispatches the split at once — the tabs stand down, the page
    /// stands on the diff — and the pull request's GitHub read fails
    /// on the repository with no origin, the failure the landing this
    /// test waits for is.
    #[gpui_kit::test]
    fn the_split_rides_the_status_bar(cx: &mut gpui_kit::TestAppContext) {
        let (app, review, _repo, cx) = status_bar_review_stage(cx, pr_target_12());
        // The open dispatches the review: the entry stands from the
        // dispatch's first word.
        cx.update(|_window, cx| {
            review.update(cx, |review, cx| {
                assert!(review.start(cx), "the open stands");
            });
        });
        assert!(
            busy_entry(&app, BUSY_SPLIT, cx),
            "the dispatch stands the status bar's entry"
        );
        assert!(
            cx.debug_bounds("status-busy").is_some(),
            "the bar stands on the split's entry"
        );
        // The outcome carries the entry down: the worker's answer
        // arrives from its own thread, parking stands allowed for the
        // wake the reply triggers. The open's fetches ride the bar too
        // — their landings carry them down with it.
        cx.cx.dispatcher.allow_parking();
        assert!(
            wait_for(cx, |cx| !busy_entry(&app, BUSY_SPLIT, cx)),
            "the outcome carries the status bar's entry down"
        );
        assert!(
            wait_for(cx, |cx| !busy_entry(&app, BUSY_DISCUSSION, cx)),
            "the discussion fetch's landing carries its entry down"
        );
        assert!(
            wait_for(cx, |cx| !busy_entry(&app, BUSY_REVIEWS, cx)),
            "the reviews fetch's landing carries its entry down"
        );
        assert!(
            cx.debug_bounds("status-busy").is_none(),
            "the busy text vanishes with its last entry"
        );
    }

    /// The open rides the status bar: the dispatch stands the entry up
    /// from its first word — the phases take over as they arrive — and
    /// the outcome carries it down, however the open ended. The
    /// repository opens for real: the tempdir keeps it alive.
    #[gpui_kit::test]
    fn the_open_rides_the_status_bar(cx: &mut gpui_kit::TestAppContext) {
        let (app, _review, repo, cx) = status_bar_review_stage(cx, pr_target_12());
        let folder = repo.path().to_path_buf();
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| app.dispatch_open_project(folder, cx));
        });
        assert!(
            busy_entry(&app, BUSY_OPEN_PROJECT, cx),
            "the dispatch stands the status bar's entry"
        );
        // The outcome arrives from the worker's thread: parking stands
        // allowed for the wake the reply triggers.
        cx.cx.dispatcher.allow_parking();
        assert!(
            wait_for(cx, |cx| !busy_entry(&app, BUSY_OPEN_PROJECT, cx)),
            "the outcome carries the entry down"
        );
    }

    /// A config save's rebuild rides the status bar: the save stands
    /// the entry up while the worker reconfigures the open session, and
    /// the rebuild's answer carries it down — a review dispatched
    /// behind the rebuild waits on the worker's single thread, and the
    /// bar says so.
    #[gpui_kit::test]
    fn the_reconfigure_rides_the_status_bar(cx: &mut gpui_kit::TestAppContext) {
        let (app, _review, _repo, cx) = status_bar_review_stage(cx, pr_target_12());
        cx.update(|_window, cx| {
            app.update(cx, RediffApp::config_saved);
        });
        assert!(
            busy_entry(&app, BUSY_RECONFIGURE, cx),
            "the save stands the status bar's entry"
        );
        // The rebuild's answer arrives from the worker's thread: no
        // session stands, so it lands at once.
        cx.cx.dispatcher.allow_parking();
        assert!(
            wait_for(cx, |cx| !busy_entry(&app, BUSY_RECONFIGURE, cx)),
            "the rebuild's answer carries the entry down"
        );
    }

    /// The publish rides the status bar: the review's submit sets the
    /// entry synchronously — while the job dispatches — and the
    /// answer's landing carries it down. The repository with no
    /// origin fails the publish at the git read, before any network.
    #[gpui_kit::test]
    fn the_publish_rides_the_status_bar(cx: &mut gpui_kit::TestAppContext) {
        let (app, review, _repo, cx) = status_bar_review_stage(cx, pr_target_12());
        cx.update(|_window, cx| {
            review.update(cx, |review, cx| {
                review.submit_review(rediff_core::github::ReviewEvent::Approve, cx);
            });
        });
        assert!(
            busy_entry(&app, BUSY_PUBLISH, cx),
            "the submit stands the status bar's entry"
        );
        assert!(
            cx.debug_bounds("status-busy").is_some(),
            "the bar stands on the publish's entry"
        );
        cx.cx.dispatcher.allow_parking();
        assert!(
            wait_for(cx, |cx| !busy_entry(&app, BUSY_PUBLISH, cx)),
            "the publish's landing carries the status bar's entry down"
        );
        assert!(
            cx.debug_bounds("status-busy").is_none(),
            "the busy text vanishes with its last entry"
        );
    }

    /// The comment post rides the status bar: the pane's post sets the
    /// entry synchronously — while the job dispatches — and the
    /// answer's landing carries it down. The repository with no
    /// origin fails the post at the git read, before any network.
    #[gpui_kit::test]
    fn the_post_rides_the_status_bar(cx: &mut gpui_kit::TestAppContext) {
        let (app, review, _repo, cx) = status_bar_review_stage(cx, pr_target_12());
        // The pane's comment box, over a real window, with text in it.
        cx.update(|window, cx| {
            review.update(cx, |review, cx| {
                let input = cx.new(|cx| gpui_kit::component::input::TextareaState::new(window, cx));
                input.update(cx, |input, cx| input.set_value("ship it", window, cx));
                review.discussion_input = Some(input);
            });
        });
        cx.update(|_window, cx| {
            review.update(cx, |review, cx| {
                review.post_discussion_comment(cx);
            });
        });
        assert!(
            busy_entry(&app, BUSY_POST_COMMENT, cx),
            "the post stands the status bar's entry"
        );
        assert!(
            cx.debug_bounds("status-busy").is_some(),
            "the bar stands on the post's entry"
        );
        cx.cx.dispatcher.allow_parking();
        assert!(
            wait_for(cx, |cx| !busy_entry(&app, BUSY_POST_COMMENT, cx)),
            "the post's landing carries the status bar's entry down"
        );
        assert!(
            cx.debug_bounds("status-busy").is_none(),
            "the busy text vanishes with its last entry"
        );
    }

    /// The base-branch fetch rides the status bar: the blocked pane's
    /// fetch sets the entry synchronously — while the job dispatches —
    /// and the answer's landing carries it down. The repository with
    /// no origin fails `git fetch origin` at the remote read, before
    /// any network.
    #[gpui_kit::test]
    fn the_base_fetch_rides_the_status_bar(cx: &mut gpui_kit::TestAppContext) {
        let (app, review, _repo, cx) = status_bar_review_stage(cx, pr_target_12());
        // The review stands blocked on a base the checkout lacks.
        cx.update(|_window, cx| {
            review.update(cx, |review, _| {
                review.blocked = Some(("blocked".to_owned(), "main".to_owned()));
            });
        });
        cx.update(|_window, cx| {
            review.update(cx, |review, cx| {
                review.fetch_base(cx);
            });
        });
        assert!(
            busy_entry(&app, BUSY_BASE_FETCH, cx),
            "the fetch stands the status bar's entry"
        );
        assert!(
            cx.debug_bounds("status-busy").is_some(),
            "the bar stands on the fetch's entry"
        );
        cx.cx.dispatcher.allow_parking();
        assert!(
            wait_for(cx, |cx| !busy_entry(&app, BUSY_BASE_FETCH, cx)),
            "the fetch's landing carries the status bar's entry down"
        );
        assert!(
            cx.debug_bounds("status-busy").is_none(),
            "the busy text vanishes with its last entry"
        );
    }

    /// The watcher's page reactions ride the end of the effect cycle:
    /// the watcher's answer lands inside a root update, and the
    /// review page's reaction — the discussion refresh, whose status
    /// entry reaches the root — ran synchronously before and panicked
    /// the entity map ("cannot update `RediffApp` while it is already
    /// being updated"). The deferral runs the reaction once the
    /// root's lease is over: the refresh dispatches, its entry stands,
    /// and its landing carries it down.
    #[gpui_kit::test]
    fn the_watcher_reactions_ride_the_end_of_the_cycle(cx: &mut gpui_kit::TestAppContext) {
        let (app, review, _repo, cx) = status_bar_review_stage(cx, pr_target_12());
        // The review page on top with a discussion fetched — the
        // watcher's update of the request it reviews refreshes it.
        cx.update(|_window, cx| {
            review.update(cx, |review, cx| {
                review.note_discussion_landed(
                    rediff_core::github::PullRequestDiscussion {
                        body: "Fixes the thing.".to_owned(),
                        author: "octo".to_owned(),
                        author_avatar: None,
                        created_at: "2026-12-01T10:00:00Z".to_owned(),
                        comments: Vec::new(),
                    },
                    cx,
                );
            });
            let stack = app.read(cx).stack.clone();
            stack.update(cx, |stack, cx| {
                stack.push(review.clone(), NavMotion::Immediate, cx);
            });
        });
        settle(cx);
        // The watcher's answer lands inside a root update — the very
        // lease the synchronous reaction used to re-enter.
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| {
                let _guard = root_guard::RootUpdateGuard::new();
                app.notify_pull_request_updates(&[PullRequestUpdate::Updated { number: 12 }], cx);
            });
        });
        // The reaction rode the update's flush — past the root's
        // lease — and the refresh dispatched: its status entry stands.
        assert!(
            busy_entry(&app, BUSY_DISCUSSION, cx),
            "the deferred refresh dispatched its fetch"
        );
        // The refresh's landing carries the entry down: the repository
        // with no origin fails it at the git read, before any network.
        cx.cx.dispatcher.allow_parking();
        assert!(
            wait_for(cx, |cx| !busy_entry(&app, BUSY_DISCUSSION, cx)),
            "the refresh's landing carries the status bar's entry down"
        );
    }

    /// ESC over a running split cancels it and takes the page home:
    /// the root's global binding reaches the loading review — no input
    /// holds the caret — the dispatch's trip-back pop runs, and the
    /// picker stands where the review was. The review carries the
    /// root's handle, as the real push gives it: the trip home writes
    /// the hover-card state back through it — the very bounce that
    /// panics when the listener leases the root for its body.
    #[gpui_kit::test]
    fn escape_cancels_a_running_split(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            cx.bind_keys([KeyBinding::new("escape", review::CancelSplit, None)]);
        });
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak.clone(), window, cx));
        });
        // Lift the gate and land on Recent, as the slash test does.
        cx.update(|_window, cx| {
            app.update(cx, |app, _cx| app.gate_blocking = false);
            if app.read(cx).current_page::<RecentScreen>(cx).is_none() {
                let recent = app.read(cx).recent.clone();
                let stack = app.read(cx).stack.clone();
                stack.update(cx, |stack, cx| {
                    stack.push(recent, NavMotion::Immediate, cx);
                });
            }
        });
        settle(cx);

        // A review with a dispatch in flight, over the picker: the
        // loading state `start` leaves it in until the worker answers.
        let review = cx.update(|window, cx| {
            let worker = crate::worker::spawn();
            let stack = app.read(cx).stack.clone();
            let window_handle = window.window_handle();
            let review = cx.new(|cx| {
                ReviewScreen::new(
                    Some(weak.clone()),
                    stack,
                    window_handle,
                    worker,
                    PathBuf::from("."),
                    crate::worker::ReviewTarget::WorkingTree,
                    gpui_kit::component::diff::DiffMode::Unified,
                    crate::comments::Reviewer::default(),
                    cx,
                )
            });
            let weak_review = review.downgrade();
            review.update(cx, |review, _| review.set_weak_self(weak_review));
            review.update(cx, |review, _| review.loading = true);
            review
        });
        cx.update(|_window, cx| {
            let stack = app.read(cx).stack.clone();
            stack.update(cx, |stack, cx| {
                stack.push(review.clone(), NavMotion::Immediate, cx);
            });
        });
        settle(cx);

        // The root handle holds focus — no input claims the stroke.
        cx.simulate_keystrokes("escape");
        settle(cx);
        let on_recent = cx.update(|_window, cx| {
            app.read(cx)
                .stack
                .read(cx)
                .current()
                .cloned()
                .is_some_and(|view| view.downcast::<RecentScreen>().is_ok())
        });
        assert!(
            on_recent,
            "ESC cancelled the running split and took the page home"
        );
    }

    /// The hover docs card rides the root: raised by the review page's
    /// watcher, it stands at the mouse's spot, drawn over every page.
    /// The markdown answer rides the rich text view — the card draws
    /// over the page with the docs parsed and laid out.
    #[gpui_kit::test]
    fn the_hover_card_rides_the_root(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        // The card the review's hover watcher would raise.
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| {
                app.hover_card = Some(HoverCard {
                    docs: HoverDocs {
                        markdown: true,
                        text: "The **symbol**.\n\n```\nfn code() {}\n```".to_owned(),
                    },
                    anchor: gpui_kit::Point::new(gpui_kit::px(100.), gpui_kit::px(100.)),
                });
                cx.notify();
            });
        });
        settle(cx);
        assert!(
            cx.debug_bounds("hover-card").is_some(),
            "the card draws over the page"
        );
    }

    /// A plain answer stands verbatim beside the mouse: no markdown
    /// reader touches it, its asterisks and all — the card still
    /// raises and draws.
    #[gpui_kit::test]
    fn the_plain_hover_card_rides_the_root(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| {
                app.hover_card = Some(HoverCard {
                    docs: HoverDocs {
                        markdown: false,
                        text: "plain *text*\nsecond line".to_owned(),
                    },
                    anchor: gpui_kit::Point::new(gpui_kit::px(100.), gpui_kit::px(100.)),
                });
                cx.notify();
            });
        });
        settle(cx);
        assert!(
            cx.debug_bounds("hover-card").is_some(),
            "the plain answer draws a card too"
        );
    }

    /// The card's keep-open reach: the region from the word's spot to
    /// the card as it stands — the travel between them included —
    /// holds the pointer, so it can reach the card to read and scroll
    /// it; away from the reach, the card holds nothing.
    #[gpui_kit::test]
    fn the_hover_cards_reach_holds_the_travel(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let weak = app.downgrade();
        let anchor = gpui_kit::Point::new(gpui_kit::px(100.), gpui_kit::px(100.));
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| {
                app.hover_card = Some(HoverCard {
                    docs: HoverDocs {
                        markdown: true,
                        text: "The **symbol**.\n\n```\nfn code() {}\n```".to_owned(),
                    },
                    anchor,
                });
                cx.notify();
            });
        });
        settle(cx);
        let region = cx
            .update(|_window, cx| app.read(cx).hover_card_region)
            .expect("the raised card carries a reach");
        assert!(
            region.contains(&anchor),
            "the word's spot stands in the reach"
        );
        // The travel: a spot between the word and the card's corner —
        // inside the union, though no card covers it yet.
        let midway = gpui_kit::Point::new(
            anchor.x + HOVER_CARD_OFFSET / 2.,
            anchor.y + HOVER_CARD_OFFSET / 2.,
        );
        assert!(
            region.contains(&midway),
            "the travel to the card stands in the reach"
        );
        let holds = cx.update(|_window, cx| crate::app::hover_card_holds(Some(&weak), midway, cx));
        assert!(holds, "the pointer inside the reach holds the card");
        let far = gpui_kit::Point::new(gpui_kit::px(5000.), gpui_kit::px(5000.));
        let holds_far = cx.update(|_window, cx| crate::app::hover_card_holds(Some(&weak), far, cx));
        assert!(!holds_far, "away from the reach, the card holds nothing");
    }

    /// The reach closes behind the pointer: the card's layer listens
    /// for the frame it paints in — a move inside the reach leaves the
    /// card standing, a move outside it stands the card down.
    #[gpui_kit::test]
    fn the_reach_closes_when_the_pointer_leaves(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        // The root's own weak handle, as the opener's initialize sets
        // it — the card's close rides it when no screen stands behind.
        let weak_self = app.downgrade();
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| {
                app.weak = Some(weak_self);
                app.hover_card = Some(HoverCard {
                    docs: HoverDocs {
                        markdown: false,
                        text: "docs".to_owned(),
                    },
                    anchor: gpui_kit::Point::new(gpui_kit::px(100.), gpui_kit::px(100.)),
                });
                cx.notify();
            });
        });
        settle(cx);
        // A move inside the reach: the card stands on.
        cx.simulate_mouse_move(
            gpui_kit::point(gpui_kit::px(120.), gpui_kit::px(120.)),
            None,
            gpui_kit::Modifiers::default(),
        );
        settle(cx);
        let stands = cx.update(|_window, cx| app.read(cx).hover_card.is_some());
        assert!(stands, "a move inside the reach leaves the card standing");
        // A move outside it: the card stands down.
        cx.simulate_mouse_move(
            gpui_kit::point(gpui_kit::px(2000.), gpui_kit::px(2000.)),
            None,
            gpui_kit::Modifiers::default(),
        );
        settle(cx);
        let stands = cx.update(|_window, cx| app.read(cx).hover_card.is_some());
        assert!(!stands, "a move outside the reach stands the card down");
    }

    /// The window's door: the pointer leaving the window stands the
    /// card down too — no move inside the window follows to tell the
    /// story, and the card would stand on nothing.
    #[gpui_kit::test]
    fn the_card_falls_when_the_pointer_leaves_the_window(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let weak_self = app.downgrade();
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| {
                app.weak = Some(weak_self);
                app.hover_card = Some(HoverCard {
                    docs: HoverDocs {
                        markdown: false,
                        text: "docs".to_owned(),
                    },
                    anchor: gpui_kit::Point::new(gpui_kit::px(100.), gpui_kit::px(100.)),
                });
                cx.notify();
            });
        });
        settle(cx);
        cx.simulate_event(gpui_kit::MouseExitEvent {
            position: gpui_kit::point(gpui_kit::px(120.), gpui_kit::px(120.)),
            pressed_button: None,
            modifiers: gpui_kit::Modifiers::default(),
        });
        settle(cx);
        let stands = cx.update(|_window, cx| app.read(cx).hover_card.is_some());
        assert!(!stands, "the pointer gone, the card goes with it");
    }

    /// The wheel over the card scrolls the docs, not the page under
    /// them: the card's hitbox occludes, so the diff's scroll listeners
    /// never enter the hit test and cannot claim the gesture. The card's
    /// own scroll takes it — a long answer scrolls inside its capped
    /// body while the card stands still.
    #[gpui_kit::test]
    fn the_wheel_over_the_card_scrolls_its_docs(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let tall: Vec<String> = (0..60)
            .map(|i| format!("Line {i} carries a sentence of prose to wrap."))
            .collect();
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| {
                app.hover_card = Some(HoverCard {
                    docs: HoverDocs {
                        markdown: false,
                        text: tall.join("\n"),
                    },
                    anchor: gpui_kit::Point::new(gpui_kit::px(100.), gpui_kit::px(100.)),
                });
                cx.notify();
            });
        });
        settle(cx);
        let card_before = cx.debug_bounds("hover-card").expect("the card draws");
        let body_before = cx
            .debug_bounds("hover-body-scroll")
            .expect("the card's scroll stands");
        cx.simulate_event(gpui_kit::ScrollEvent {
            position: card_before.center(),
            delta: gpui_kit::ScrollDelta::Lines(gpui_kit::point(0., -3.)),
            ..Default::default()
        });
        settle(cx);
        let card_after = cx.debug_bounds("hover-card").expect("the card still draws");
        let body_after = cx
            .debug_bounds("hover-body-scroll")
            .expect("the card's scroll stands");
        assert_eq!(
            card_after.origin, card_before.origin,
            "the wheel over the card leaves the card standing"
        );
        assert!(
            body_after.origin.y < body_before.origin.y,
            "the docs scroll within the card: {body_before:?} -> {body_after:?}"
        );
    }

    /// The markdown answer scrolls the same way: the rich view's
    /// paragraphs ride the card's capped body, and the wheel over the
    /// card moves them, not the page beneath.
    #[gpui_kit::test]
    fn the_wheel_over_the_card_scrolls_the_markdown_docs(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let tall: Vec<String> = (0..40)
            .map(|i| format!("Paragraph {i} carries a sentence of prose to wrap."))
            .collect();
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| {
                app.hover_card = Some(HoverCard {
                    docs: HoverDocs {
                        markdown: true,
                        text: tall.join("\n\n"),
                    },
                    anchor: gpui_kit::Point::new(gpui_kit::px(100.), gpui_kit::px(100.)),
                });
                cx.notify();
            });
        });
        settle(cx);
        let card_before = cx.debug_bounds("hover-card").expect("the card draws");
        let body_before = cx
            .debug_bounds("hover-body-scroll")
            .expect("the card's scroll stands");
        cx.simulate_event(gpui_kit::ScrollEvent {
            position: card_before.center(),
            delta: gpui_kit::ScrollDelta::Lines(gpui_kit::point(0., -3.)),
            ..Default::default()
        });
        settle(cx);
        let card_after = cx.debug_bounds("hover-card").expect("the card still draws");
        let body_after = cx
            .debug_bounds("hover-body-scroll")
            .expect("the card's scroll stands");
        assert_eq!(
            card_after.origin, card_before.origin,
            "the wheel over the card leaves the card standing"
        );
        assert!(
            body_after.origin.y < body_before.origin.y,
            "the markdown scrolls within the card: {body_before:?} -> {body_after:?}"
        );
    }

    /// The status bar stands at the window's bottom on every screen —
    /// idle included: it is the app's footer, and it never takes itself
    /// down. What rides it is the work: the entries' text stands while
    /// an entry does, and the bar stands quiet once its last one goes.
    #[gpui_kit::test]
    fn the_status_bar_stands_on_every_screen_and_carries_busy_work(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        settle(cx);
        // Idle: the bar stands, saying nothing.
        assert!(
            cx.debug_bounds("status-bar").is_some(),
            "the idle app stands its status bar"
        );
        assert!(
            cx.debug_bounds("status-busy").is_none(),
            "an idle bar carries no busy text"
        );
        let idle_bounds = cx.debug_bounds("status-bar");
        // Busy: the entry's text stands on the bar.
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| {
                app.set_busy(BUSY_PULL_REQUESTS, Some("Fetching pull requests…"), cx);
            });
        });
        settle(cx);
        assert!(
            cx.debug_bounds("status-bar").is_some(),
            "the bar stands under the busy entry"
        );
        assert!(
            cx.debug_bounds("status-busy").is_some(),
            "the busy entry renders on the bar"
        );
        // The bar's height is the same whether idle or busy: the
        // entries arrive and leave without the layout jumping under
        // them. (The widths differ — the idle region carries no
        // text — the jump is vertical, so the height is what stands
        // equal.)
        let busy_bounds = cx.debug_bounds("status-bar");
        assert_eq!(
            busy_bounds.map(|bounds| bounds.size.height),
            idle_bounds.map(|bounds| bounds.size.height),
            "the bar's height holds steady: {idle_bounds:?} -> {busy_bounds:?}"
        );
        // A second activity stands beside the first.
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| {
                app.set_busy(BUSY_LSP_DOWNLOADS, Some("Downloading `rust-analyzer`…"), cx);
            });
        });
        settle(cx);
        assert!(
            cx.debug_bounds("status-busy").is_some(),
            "the second entry joins the bar"
        );
        // Cleared one by one: the text stands while an entry does.
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| {
                app.set_busy(BUSY_PULL_REQUESTS, None, cx);
            });
        });
        settle(cx);
        assert!(
            cx.debug_bounds("status-busy").is_some(),
            "the bar carries the text while an entry does"
        );
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| {
                app.set_busy(BUSY_LSP_DOWNLOADS, None, cx);
            });
        });
        settle(cx);
        assert!(
            cx.debug_bounds("status-busy").is_none(),
            "the text vanishes with its last entry"
        );
        assert!(
            cx.debug_bounds("status-bar").is_some(),
            "the idle bar stands all the same"
        );
    }

    /// Ctrl+P raises the command palette: the dialog stands over
    /// whatever page is on top. The window stands under the component
    /// root — the dialog layer rides its window state, the same wrapper
    /// `gpui_kit::open_window` installs.
    #[gpui_kit::test]
    fn the_command_palette_opens_on_ctrl_p(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            cx.bind_keys([KeyBinding::new("ctrl-p", OpenCommandPalette, None)]);
            cx.set_reduce_motion(true);
        });
        let app_slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = app_slot.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| RediffApp::new(None, window, cx));
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let app = app_slot.borrow().clone().expect("the root view");
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak.clone(), window, cx));
        });
        settle(cx);

        cx.simulate_keystrokes("ctrl-p");
        settle(cx);
        assert!(
            cx.debug_bounds("dialog-0").is_some(),
            "Ctrl+P raises the command palette"
        );
    }

    /// The palette's entries run the root's navigation: the layout's
    /// index paths map onto the commands, and the commands drive the
    /// stack — the projects list, and Settings at a sub-menu page.
    #[gpui_kit::test]
    fn the_palette_entries_drive_the_navigation(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak.clone(), window, cx));
        });
        // Lift the gate and stand Settings up, so navigating away is
        // observable.
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| {
                app.gate_blocking = false;
                app.goto_settings(cx);
            });
        });
        settle(cx);

        // The layout the palette builds — the very one the dialog maps
        // index paths through.
        let (_groups, layout) = cx.update(|_window, cx| app.read(cx).palette_layout(cx));

        // The Project group: the three tabs, then the stage-all entry —
        // the rows the confirm's index paths map onto, in order. (No
        // project stands open here: the entries' disabled states ride
        // the items, not the command list.)
        assert_eq!(
            layout[1],
            vec![
                PaletteCommand::ShowTab(ProjectTab::PullRequests),
                PaletteCommand::ShowTab(ProjectTab::Local),
                PaletteCommand::ShowTab(ProjectTab::Remote),
                PaletteCommand::StageAll,
            ],
            "the Project group lays the tabs out, stage-all last"
        );

        // The Navigate group's first entry: the projects list.
        cx.update(|window, cx| {
            run_palette_command(&weak, &layout, &IndexPath::new(0).section(0), window, cx);
        });
        settle(cx);
        let on_recent =
            cx.update(|_window, cx| app.read(cx).current_page::<RecentScreen>(cx).is_some());
        assert!(on_recent, "the projects-list entry lands on Recent");

        // The Settings group's GitHub entry (row 2): Settings at the
        // GitHub page (page 1).
        cx.update(|window, cx| {
            run_palette_command(&weak, &layout, &IndexPath::new(2).section(2), window, cx);
        });
        settle(cx);
        let (on_settings, page_ix) = cx.update(|_window, cx| {
            let app = app.read(cx);
            (
                app.current_page::<SettingsScreen>(cx).is_some(),
                app.settings.read(cx).selected_page_ix(cx),
            )
        });
        assert!(on_settings, "the GitHub entry stands Settings up");
        assert_eq!(page_ix, 1, "the GitHub entry selects the GitHub page");
    }

    /// The palette's project entries switch the open project's picker:
    /// the entry stands the project up and lands its tab.
    #[gpui_kit::test]
    fn the_palette_project_entries_switch_the_tabs(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let repo = crate::testutil::repo_with_branches();
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak.clone(), window, cx));
            app.update(cx, |app, _cx| app.gate_blocking = false);
        });

        // A project screen over the fixture repo, standing as the open
        // project — the root keeps it beyond the stack, as an open rides.
        // A remote ref stands so the Remote tab is visible.
        let info = crate::worker::ProjectInfo {
            repo_root: PathBuf::from("."),
            branches: vec!["feature".to_owned(), "main".to_owned()],
            remote_branches: vec!["origin/hotfix".to_owned()],
            current: Some("main".to_owned()),
            default_branch: Some("main".to_owned()),
            working_tree: None,
            unstaged: None,
            identity: rediff_core::git::GitIdentity::default(),
        };
        let (stack, worker, window_handle) = cx.update(|_window, cx| {
            let app = app.read(cx);
            (app.stack.clone(), app.worker.clone(), app.window_handle)
        });
        let project = cx.update(|window, cx| {
            cx.new(|cx| {
                ProjectScreen::new(
                    None,
                    stack,
                    repo.path().to_path_buf(),
                    &info,
                    window_handle,
                    worker,
                    window,
                    cx,
                )
            })
        });
        cx.update(|_window, cx| {
            app.update(cx, |app, _cx| {
                app.current_project = Some(project.clone());
            });
        });

        // The Project group's Local-branches entry (section 1, row 1).
        let (_groups, layout) = cx.update(|_window, cx| app.read(cx).palette_layout(cx));
        cx.update(|window, cx| {
            run_palette_command(&weak, &layout, &IndexPath::new(1).section(1), window, cx);
        });
        settle(cx);

        let on_project =
            cx.update(|_window, cx| app.read(cx).current_page::<ProjectScreen>(cx).is_some());
        assert!(on_project, "the entry stands the open project up");
        let tab = cx.update(|_window, cx| project.read(cx).active_tab(cx));
        assert_eq!(tab, ProjectTab::Local, "the entry lands the Local tab");

        // The Remote-branches entry (section 1, row 2) switches
        // likewise.
        cx.update(|window, cx| {
            run_palette_command(&weak, &layout, &IndexPath::new(2).section(1), window, cx);
        });
        settle(cx);
        let remote = cx.update(|_window, cx| project.read(cx).active_tab(cx));
        assert_eq!(remote, ProjectTab::Remote, "the entry lands the Remote tab");
    }

    /// The palette's stage-all entry carries the whole workflow: the
    /// worker's `git add -A` lands — the leftover file stands in the
    /// index — and the staged review rises over it.
    #[gpui_kit::test]
    fn the_palette_stage_all_entry_stages_and_opens_the_review(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let repo = crate::testutil::repo_with_branches();
        // The leftover: an untracked file `git add -A` picks up.
        std::fs::write(repo.path().join("leftover.txt"), "content\n").expect("writes the leftover");

        // The window stands under the component root: the stage's toast
        // drains through the notification layer, which rides its window
        // state — the same wrapper `gpui_kit::open_window` installs.
        let app_slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = app_slot.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| RediffApp::new(None, window, cx));
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let app = app_slot.borrow().clone().expect("the root view");
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak.clone(), window, cx));
            app.update(cx, |app, _cx| app.gate_blocking = false);
        });

        // The project screen over the fixture repo — its root the real
        // one, for the stage rides it; the count the strip would read.
        // The root's weak handle rides too: the review that rises reads
        // the diff mode through it.
        let info = crate::worker::ProjectInfo {
            repo_root: repo.path().to_path_buf(),
            branches: vec!["main".to_owned()],
            remote_branches: vec![],
            current: Some("main".to_owned()),
            default_branch: Some("main".to_owned()),
            working_tree: None,
            unstaged: Some(1),
            identity: rediff_core::git::GitIdentity::default(),
        };
        let (stack, worker, window_handle) = cx.update(|_window, cx| {
            let app = app.read(cx);
            (app.stack.clone(), app.worker.clone(), app.window_handle)
        });
        let project = cx.update(|window, cx| {
            cx.new(|cx| {
                ProjectScreen::new(
                    Some(weak.clone()),
                    stack,
                    repo.path().to_path_buf(),
                    &info,
                    window_handle,
                    worker,
                    window,
                    cx,
                )
            })
        });
        cx.update(|_window, cx| {
            app.update(cx, |app, _cx| {
                app.current_project = Some(project.clone());
            });
        });

        // The worker answers from its own thread: the test scheduler
        // takes such a wake as non-determinism unless parking stands
        // allowed (the same stance the fetch tests take).
        cx.cx.dispatcher.allow_parking();

        // The Project group's stage-all entry (section 1, row 3).
        let (_groups, layout) = cx.update(|_window, cx| app.read(cx).palette_layout(cx));
        cx.update(|window, cx| {
            run_palette_command(&weak, &layout, &IndexPath::new(3).section(1), window, cx);
        });

        // Park until the stage lands: the leftover stands in the index.
        // The diff reads the index against HEAD — an unstaged leftover
        // never appears in it.
        let staged = wait_for(cx, |_| {
            let out = std::process::Command::new("git")
                .args([
                    "-C",
                    repo.path().to_str().expect("utf8 path"),
                    "diff",
                    "--cached",
                    "--no-ext-diff",
                    "--name-only",
                ])
                .output()
                .expect("git runs");
            String::from_utf8_lossy(&out.stdout).contains("leftover.txt")
        });
        assert!(
            staged,
            "the stage-all entry stages the leftover file into the index"
        );

        // …and the staged review rises over the picker once it lands.
        let review_up = wait_for(cx, |cx| {
            cx.update(|_window, cx| app.read(cx).current_page::<ReviewScreen>(cx).is_some())
        });
        assert!(
            review_up,
            "the staged review stands up after the stage lands"
        );
    }

    /// The stage-all entry with nothing left to stage still opens the
    /// review: changes already standing in the index are worth opening
    /// on their own — the review rises with the entry, no stage
    /// round-trip holding it back.
    #[gpui_kit::test]
    fn the_palette_stage_all_entry_opens_the_review_with_nothing_left_to_stage(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let repo = crate::testutil::repo_with_branches();
        // The staged change: a file in the index, no leftovers beyond
        // it — the state the entry must still answer to.
        std::fs::write(repo.path().join("staged.txt"), "content\n").expect("writes the file");
        let added = std::process::Command::new("git")
            .args([
                "-C",
                repo.path().to_str().expect("utf8 path"),
                "add",
                "staged.txt",
            ])
            .status()
            .expect("git add runs");
        assert!(added.success(), "the file stands staged");

        // The window stands under the component root — the same wrapper
        // the stage-all test installs.
        let app_slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = app_slot.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| RediffApp::new(None, window, cx));
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let app = app_slot.borrow().clone().expect("the root view");
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak.clone(), window, cx));
            app.update(cx, |app, _cx| app.gate_blocking = false);
        });

        // The project screen over the fixture repo: the index carries
        // the staged file, the working tree no leftovers. The root's
        // weak handle rides: the review reads the diff mode through it.
        let info = crate::worker::ProjectInfo {
            repo_root: repo.path().to_path_buf(),
            branches: vec!["main".to_owned()],
            remote_branches: vec![],
            current: Some("main".to_owned()),
            default_branch: Some("main".to_owned()),
            working_tree: Some(rediff_core::git::WorkingTreeStats {
                files: 1,
                added: 1,
                deleted: 0,
            }),
            unstaged: None,
            identity: rediff_core::git::GitIdentity::default(),
        };
        let (stack, worker, window_handle) = cx.update(|_window, cx| {
            let app = app.read(cx);
            (app.stack.clone(), app.worker.clone(), app.window_handle)
        });
        let project = cx.update(|window, cx| {
            cx.new(|cx| {
                ProjectScreen::new(
                    Some(weak.clone()),
                    stack,
                    repo.path().to_path_buf(),
                    &info,
                    window_handle,
                    worker,
                    window,
                    cx,
                )
            })
        });
        cx.update(|_window, cx| {
            app.update(cx, |app, _cx| {
                app.current_project = Some(project.clone());
            });
        });

        // The worker answers from its own thread: the test scheduler
        // takes such a wake as non-determinism unless parking stands
        // allowed.
        cx.cx.dispatcher.allow_parking();

        // The Project group's stage-all entry (section 1, row 3).
        let (_groups, layout) = cx.update(|_window, cx| app.read(cx).palette_layout(cx));
        cx.update(|window, cx| {
            run_palette_command(&weak, &layout, &IndexPath::new(3).section(1), window, cx);
        });

        // The review rises with the entry — no stage round-trip holds
        // it back: with nothing left to stage, there is nothing to wait
        // for. (Had the entry staged first, the review would stand
        // only after the worker's answer — not yet.)
        let up = cx.update(|_window, cx| app.read(cx).current_page::<ReviewScreen>(cx).is_some());
        assert!(
            up,
            "the review stands up with the entry, nothing left to stage"
        );

        // And it stays: the session's own start lands without taking
        // the page back down.
        settle(cx);
        let still_up =
            cx.update(|_window, cx| app.read(cx).current_page::<ReviewScreen>(cx).is_some());
        assert!(still_up, "the review stays up through the session's start");
    }

    /// Enter on the selected row carries the whole selection: the
    /// project opens through the root — the folder is no repo here, so
    /// the open's failure toasts through the notification layer, which
    /// is why the window stands under the component root — and the
    /// list's search stands cleared: the filter does not survive the
    /// visit.
    #[gpui_kit::test]
    fn enter_on_a_selected_project_clears_the_list_search(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        // One real directory seeds the list — it exists so the load
        // keeps it, and it is no repo: the open below takes the flow's
        // failure branch, which the clear must not care about.
        let dir = tempfile::tempdir().expect("tempdir");
        let alpha = dir.path().join("alpha");
        std::fs::create_dir(&alpha).expect("alpha");
        let store_path = dir.path().join("recent.json");
        std::fs::write(
            &store_path,
            serde_json::to_string(&crate::recent::RecentFile {
                entries: vec![alpha],
            })
            .expect("serializes"),
        )
        .expect("writes");
        let store = crate::recent::RecentStore::load_at(&store_path);

        let app_slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = app_slot.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| RediffApp::new(None, window, cx));
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let app = app_slot.borrow().clone().expect("the root view");
        let weak = app.downgrade();
        cx.update(|window, cx| {
            app.update(cx, |app, cx| app.initialize(weak.clone(), window, cx));
        });

        // The seeded list stands on the stack — the Enter listener and
        // the topbar both read the current page — carrying the root's
        // handle, so the selection drives the real open flow.
        let recent = cx.update(|window, cx| {
            let screen = cx.new(|cx| RecentScreen::new_with_store(store, window, cx));
            screen.update(cx, |screen, _| screen.set_weak(weak.clone()));
            screen
        });
        cx.update(|_window, cx| {
            app.update(cx, |app, cx| {
                app.gate_blocking = false;
                let stack = app.stack.clone();
                stack.update(cx, |stack, cx| {
                    stack.clear(cx);
                    stack.push(recent.clone(), NavMotion::Immediate, cx);
                });
                cx.notify();
            });
        });
        settle(cx);

        // Typing stands the filter up: the keystrokes reach the box,
        // the subscription sets the query and the first-match
        // selection.
        cx.update(|window, cx| {
            recent.update(cx, |screen, cx| screen.focus_search(window, cx));
        });
        cx.simulate_input("alph");
        let typed = cx.update(|_window, cx| {
            (
                recent.read(cx).query().to_owned(),
                recent.read(cx).selected_index(),
            )
        });
        assert_eq!(typed.0, "alph", "the typing filters the list");
        assert_eq!(typed.1, Some(0), "the first match stands selected");

        // The worker answers from its own thread: parking stands
        // allowed for the wake the open's reply triggers.
        cx.cx.dispatcher.allow_parking();

        // Enter on the selection: the open rides, the filter clears.
        cx.simulate_keystrokes("enter");

        // Park until the open's answer lands — the failure's toast
        // drains with it — then read the search state.
        let answered = wait_for(cx, |cx| {
            cx.update(|_window, cx| app.read(cx).opening.is_none())
        });
        assert!(answered, "the open's answer lands");

        let cleared = cx.update(|_window, cx| {
            let screen = recent.read(cx);
            (
                screen.search.read(cx).value().to_string(),
                screen.query().to_owned(),
                screen.selected_index(),
            )
        });
        assert_eq!(cleared.0, "", "Enter cleared the box");
        assert_eq!(cleared.1, "", "Enter cleared the standing query");
        assert_eq!(cleared.2, None, "Enter cleared the selection");
    }
}
