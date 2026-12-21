//! The root view: navigation is a gpui-base [`NavStack`] of
//! self-rendering pages — the root owns the stack and mediates every
//! transition; the screens (`screens/`) own their state and behavior.
//! The window's chrome is a topbar across the top — brand, the current
//! page's search (45% of the bar), the `/` hint — on every page but
//! Settings, and a vertical sidebar on the left — projects list, current
//! project, Settings — rendered on every page but the diff viewer, which
//! takes the whole window. Also here: the shared config and
//! the startup gate, the global UI settings every screen reads, the
//! notification hub, and the hand-off to the theme policy (`theme.rs`).

use std::{collections::VecDeque, path::PathBuf};

use gpui_kit::{
    AnyWindowHandle, App, AppContext, Context, Entity, FocusHandle, Focusable as _, Render,
    Subscription, WeakEntity, Window,
    base::{NavMotion, NavStack, NavStackEvent, NavStackState},
    component::{
        ActiveTheme as _, WindowExt as _, h_flex,
        input::{Enter, MoveDown, MoveUp},
        notification::Notification,
        spinner::Spinner,
        v_flex,
    },
    div,
    prelude::*,
};
use rediff_core::config::RediffConfig;

use crate::{
    config, entity,
    screens::{
        project::ProjectScreen, recent::RecentScreen, review::ReviewScreen,
        settings::SettingsScreen,
    },
    settings::{DiffModePref, TestsFilter, UiSettings},
    theme, ui,
    worker::{self, Outcome, WorkerHandle},
};

// App-level actions: quit and the topbar-search focus key. The macro
// derives PartialEq on the unit-struct actions — Eq would be the honest
// companion, but the derive set is the macro's decision; the inner
// attribute silences the nursery lint against its expansion (an outer
// attribute on a macro invocation never reaches the generated items).
mod actions {
    #![allow(clippy::derive_partial_eq_without_eq)]
    gpui_kit::actions!(rediff, [Quit, FocusSearch]);
}
// Re-exported so `main.rs` can bind the keys.
pub use actions::{FocusSearch, Quit};

/// How a notification reads: errors stick with a Copy action — a long git
/// stderr must not evaporate mid-read; hints and confirmations fade on
/// their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toast {
    Error,
    Info,
    Success,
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
    /// blocked until it validates.
    gate_blocking: bool,

    // The global UI settings — theme, diff style, highlighting, the
    // Tests filter, wrapping. Every screen reads them; the Settings page
    // and the review page's Options menu write them through the setters
    // below, so persistence has one path.
    pub ui: UiSettings,

    // Navigation: a last-in-first-out stack of pages; the pages render
    // themselves, the root decides the transitions.
    stack: Entity<NavStackState>,
    /// A project open is in flight: the loading state takes the whole
    /// content area while this is set.
    opening: Option<PathBuf>,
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

    worker: WorkerHandle,
    /// Stamps every open job; results for superseded generations are
    /// ignored.
    generation: u64,
    /// Notifications queued outside a render (worker replies land in async
    /// contexts with no `Window`) — drained at the top of every render.
    notifications: VecDeque<Notification>,
}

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
            folder_arg,
            recent,
            settings,
            current_project: None,
            worker,
            generation: 0,
            notifications: VecDeque::new(),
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
    /// the focus-restoration policy is registered, and the startup gate
    /// runs. Everything after `set_weak` can reach the root through it.
    pub fn initialize(
        &mut self,
        weak: WeakEntity<Self>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_weak(weak, cx);
        self.watch_system_appearance(window, cx);
        self.restore_focus_on_loss(window, cx);
        self.startup(window, cx);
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

    /// The current page as a given screen type, if that is what is on top.
    fn current_page<T: 'static>(&self, cx: &App) -> Option<Entity<T>> {
        self.stack.read(cx).current().cloned()?.downcast::<T>().ok()
    }

    /// The topbar's search input: the current page's own search state.
    /// `None` — no topbar — on Settings (which has no search of its own
    /// and is where the startup gate holds the app), while a project
    /// open covers the stack, and before any page lands. Every other
    /// screen owns a search input, so the bar stands over all of them.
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
                app.update(cx, |app, cx| app.dispatch_open_project(folder, cx));
            }
        })
        .detach();
    }

    /// Kick the worker at `folder`: repo-root check, branch list, current
    /// marker. On success the stack is replaced by the new project; on
    /// failure the app stays where it is and notifies.
    pub(crate) fn dispatch_open_project(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.opening = Some(folder.clone());
        cx.notify();

        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::OpenProject {
            folder: folder.clone(),
            config: self.config.clone(),
            reply: tx,
        }) {
            self.opening = None;
            self.notify(
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            return;
        }

        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(app) = this.upgrade() {
                app.update(cx, |app, cx| {
                    app.on_open_outcome(generation, folder, outcome, cx);
                });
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
        // The root keeps the page beyond the stack: the sidebar's
        // current-project item navigates back to it even after the
        // projects list replaced it on the stack.
        self.current_project = Some(project.clone());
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
        // rebuild them on their existing repos. Fire-and-forget — the
        // next split picks the new config up either way.
        if !self.worker.send(worker::Job::Reconfigure {
            config: self.config.clone(),
        }) {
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

    /// Arrow/Enter in a topbar search navigate the page's list instead
    /// of moving the caret: the input owns those keys in its own key
    /// context, and the list never takes focus while typing. Captured
    /// on the root — an ancestor of both — and only while that search
    /// actually has focus, so every other input (Settings, the comment
    /// composer) keeps its keys.
    fn capture_search_keys(
        root: gpui_kit::Div,
        recent: &Entity<RecentScreen>,
        project: Option<&Entity<ProjectScreen>>,
    ) -> gpui_kit::Div {
        root.capture_action({
            let recent = recent.clone();
            let project = project.cloned();
            move |_: &MoveDown, window, cx| {
                if search_focused(&recent.read(cx).search, window, cx) {
                    recent.update(cx, |screen, cx| screen.navigate_search(true, cx));
                    cx.stop_propagation();
                } else if let Some(project) = &project
                    && search_focused(&project.read(cx).search, window, cx)
                {
                    project.update(cx, |screen, cx| screen.navigate_search(true, window, cx));
                    cx.stop_propagation();
                }
            }
        })
        .capture_action({
            let recent = recent.clone();
            let project = project.cloned();
            move |_: &MoveUp, window, cx| {
                if search_focused(&recent.read(cx).search, window, cx) {
                    recent.update(cx, |screen, cx| screen.navigate_search(false, cx));
                    cx.stop_propagation();
                } else if let Some(project) = &project
                    && search_focused(&project.read(cx).search, window, cx)
                {
                    project.update(cx, |screen, cx| screen.navigate_search(false, window, cx));
                    cx.stop_propagation();
                }
            }
        })
        .capture_action({
            let recent = recent.clone();
            let project = project.cloned();
            move |_: &Enter, window, cx| {
                let handled = if search_focused(&recent.read(cx).search, window, cx) {
                    recent.update(cx, RecentScreen::confirm_search)
                } else if let Some(project) = &project
                    && search_focused(&project.read(cx).search, window, cx)
                {
                    project.update(cx, ProjectScreen::confirm_search)
                } else {
                    false
                };
                if handled {
                    cx.stop_propagation();
                }
            }
        })
    }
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

/// Whether the window's focus is in `search` — the only state in which
/// the root's arrow/Enter capture may take those keys off the input.
fn search_focused(
    search: &Entity<gpui_kit::component::input::InputState>,
    window: &Window,
    cx: &App,
) -> bool {
    window.focused(cx) == Some(search.read(cx).focus_handle(cx))
}

impl Render for RediffApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Drain queued notifications (worker replies land without a
        // Window).
        while let Some(note) = self.notifications.pop_front() {
            window.push_notification(note, cx);
        }

        // A project open is in flight: loading takes the whole content
        // area over the stack. The sidebar hides too — its navigation
        // would mutate the covered stack, and the completed open replaces
        // it anyway. The topbar hides with them: the covered page's
        // search would filter a list nobody can see.
        let opening_name = self.opening.as_deref().map(entity::display_name);
        let stack = self.stack.clone();
        let topbar = self
            .topbar_search(cx)
            .map(|search| ui::topbar::render(&search, cx));
        let sidebar = if self.opening.is_some() {
            None
        } else {
            let project_open = self.current_project.is_some();
            self.sidebar_page(cx)
                .map(|page| ui::sidebar::render(self.weak.as_ref(), page, project_open, cx))
        };

        let root = Self::capture_search_keys(
            v_flex()
                .size_full()
                // The theme's background paints the whole window — without it
                // the platform default (white) shows through every unpainted
                // surface.
                .bg(cx.theme().background)
                .track_focus(&self.focus_handle),
            &self.recent,
            self.current_project.as_ref(),
        );

        root.on_action(cx.listener(|_, _: &Quit, _window, cx| {
            cx.quit();
        }))
        .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
            // The topbar search belongs to the page on top; the
            // root only knows which one that is. The window goes
            // along: the screens focus through it directly, since
            // a `window_handle.update` from inside key dispatch
            // would re-enter `update_window` and fail.
            if let Some(recent) = this.current_page::<RecentScreen>(cx) {
                recent.update(cx, |screen, cx| screen.focus_search(window, cx));
            } else if let Some(project) = this.current_page::<ProjectScreen>(cx) {
                project.update(cx, |screen, cx| screen.focus_search(window, cx));
            } else if let Some(review) = this.current_page::<ReviewScreen>(cx) {
                review.update(cx, |screen, cx| screen.focus_search(window, cx));
            }
        }))
        .when_some(topbar, gpui_kit::ParentElement::child)
        .child(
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
                        column.child(loading_pane(opening_name, cx))
                    } else {
                        column.child(
                            NavStack::new(&stack)
                                .size_full()
                                .overflow_hidden()
                                .item(|page, _, _| page.into_any_element()),
                        )
                    }
                }),
        )
    }
}

/// The centered loading pane: spinner + a line of text.
fn loading_pane(name: Option<String>, cx: &Context<RediffApp>) -> impl IntoElement {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_3()
        .child(Spinner::new())
        .when_some(name, |this, name| {
            this.child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("Opening {name}…")),
            )
        })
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

        // Settings has no topbar: pushing it unmounts the recent search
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
}
