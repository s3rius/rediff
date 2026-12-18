//! The root view (§5.1): navigation is a gpui-base [`NavStack`] of
//! self-rendering pages — the root owns the stack and mediates every
//! transition; the screens (`screens/`) own their state and behavior.
//! The window's chrome is a vertical sidebar on the left — projects list,
//! current project, Settings — rendered on every page but the diff
//! viewer, which takes the whole window. Also here: the shared config and
//! the startup gate, the notification hub, and the theme policy.

use std::{collections::VecDeque, path::PathBuf};

use gpui_kit::{
    AnyWindowHandle, App, AppContext, Context, Entity, FocusHandle, Render, Subscription,
    WeakEntity, Window,
    base::{NavMotion, NavStack, NavStackEvent, NavStackState},
    component::{
        ActiveTheme as _, WindowExt as _, h_flex, notification::Notification, spinner::Spinner,
        v_flex,
    },
    div,
    prelude::*,
};
use rediff_core::RediffConfig;

use crate::{
    config, entity,
    screens::{
        project::ProjectScreen, recent::RecentScreen, review::ReviewScreen,
        settings::SettingsScreen,
    },
    ui,
    worker::{self, Outcome, WorkerHandle},
};

// App-level actions (§6.8): quit and the branch-search focus key. The
// macro derives PartialEq on the unit-struct actions — Eq would be the
// honest companion, but the derive set is the macro's decision; the inner
// attribute silences the nursery lint against its expansion (an outer
// attribute on a macro invocation never reaches the generated items).
mod actions {
    #![allow(clippy::derive_partial_eq_without_eq)]
    gpui_kit::actions!(rediff, [Quit, FocusBranchSearch]);
}
// Re-exported so `main.rs` can bind the keys.
pub use actions::{FocusBranchSearch, Quit};

/// The root view.
pub struct RediffApp {
    /// Set by the opener right after construction (the entity does not
    /// exist yet inside `new`); callbacks that outlive a render capture it
    /// instead of borrowing `self`.
    pub(crate) weak: Option<WeakEntity<Self>>,
    pub(crate) window_handle: AnyWindowHandle,
    focus_handle: FocusHandle,
    subscriptions: Vec<Subscription>,

    // Config & the startup gate (§5.6, §3 #10).
    pub(crate) config_path: PathBuf,
    pub(crate) config: RediffConfig,
    /// Empty ⇒ the LLM is configured; otherwise the startup gate holds.
    pub(crate) gate_missing: Vec<String>,
    /// The gate is active: Settings shows the LLM tab and progress is
    /// blocked until it validates.
    pub(crate) gate_blocking: bool,

    // Navigation (§5.1): a last-in-first-out stack of pages; the pages
    // render themselves, the root decides the transitions.
    stack: Entity<NavStackState>,
    /// A project open is in flight: the loading state takes the whole
    /// content area while this is set (§6.1).
    opening: Option<PathBuf>,
    /// The folder argument from argv (§6.1), if any.
    folder_arg: Option<PathBuf>,

    // Pages that outlive their place on the stack: recents and settings
    // are built once and kept (the settings form preserves unsaved edits);
    // the project page is created per open and the root keeps it beyond
    // the stack's ownership, so the sidebar's current-project item can
    // navigate back to it even after the projects list replaced it on the
    // stack; review pages are created per use and the stack owns them.
    recent: Entity<RecentScreen>,
    pub(crate) settings: Entity<SettingsScreen>,
    /// The open project's page, kept alive by the root: the sidebar's
    /// current-project item navigates back to it. `None` until a project
    /// opens (§6.1).
    current_project: Option<Entity<ProjectScreen>>,

    worker: WorkerHandle,
    /// Stamps every open job; results for superseded generations are
    /// ignored (§5.4).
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

        // Config: the CLI-compatible loader (§5.6). A load failure is a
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
        let recent = cx.new(|_cx| RecentScreen::new());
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
            app.notify(format!("cannot load the config: {err}"));
        }
        app
    }

    /// The weak handle, set by the opener right after construction — and
    /// propagated to the pages that exist already (project and review are
    /// built later, once it is set).
    pub fn set_weak(&mut self, weak: WeakEntity<Self>, cx: &mut Context<Self>) {
        self.weak = Some(weak.clone());
        self.recent
            .update(cx, |recent, _| recent.set_weak(weak.clone()));
        self.settings
            .update(cx, |settings, _| settings.set_weak(weak));
    }

    /// Post-construction startup (§6.1): the gate check and the argv
    /// folder open. Both run after `set_weak`, so the pages can reach the
    /// root by then.
    pub fn startup(&mut self, cx: &mut Context<Self>) {
        // The root grabs keyboard focus right away: until some element is
        // focused, every keybinding and action (Quit, `/`) silently dies
        // until the user happens to click something.
        let focus = self.focus_handle.clone();
        let _ = self.window_handle.update(cx, |_view, window, cx| {
            window.focus(&focus, cx);
        });

        self.gate_missing = config::missing_fields(&self.config);
        if self.gate_missing.is_empty() {
            // Recent is the root; a folder argument opens over it (§6.1),
            // with the loading state covering the stack meanwhile.
            let recent = self.recent.clone();
            let stack = self.stack.clone();
            stack.update(cx, |stack, cx| {
                stack.push(recent, NavMotion::Immediate, cx);
            });
            if let Some(folder) = self.folder_arg.clone() {
                self.dispatch_open_project(folder, cx);
            }
        } else {
            // The startup gate (§3 #10): an incomplete LLM config opens
            // into Settings → LLM as the stack root — there is nowhere to
            // go back to until it validates. Quit stays available.
            self.gate_blocking = true;
            let settings = self.settings.clone();
            let stack = self.stack.clone();
            stack.update(cx, |stack, cx| {
                stack.push(settings, NavMotion::Immediate, cx);
            });
        }
    }

    // ------------------------------------------------------------------
    // Notifications (§6.7)
    // ------------------------------------------------------------------

    /// Queue an error notification. The render drain pushes it through the
    /// window's notification layer. Screens reach this through their root
    /// handle — toasts live in one place.
    pub fn notify(&mut self, message: impl Into<String>) {
        self.notifications.push_back(ui::notify::error(message));
    }

    /// Queue an informational notification — plain and auto-dismissing,
    /// unlike `notify`'s sticky error (§6.7).
    pub fn notify_info(&mut self, message: impl Into<String>) {
        self.notifications.push_back(ui::notify::info(message));
    }

    /// Queue a success notification — the same auto-dismissing shape as
    /// `notify_info` (§6.7).
    pub fn notify_success(&mut self, message: impl Into<String>) {
        self.notifications.push_back(ui::notify::success(message));
    }

    // ------------------------------------------------------------------
    // Navigation (§5.1)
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
    // Opening projects (§6.1, §6.2)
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
    /// marker (§5.3). On success the stack is replaced by the new project;
    /// on failure the app stays where it is and notifies (§6.2).
    pub(crate) fn dispatch_open_project(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.opening = Some(folder.clone());
        cx.notify();

        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::OpenProject {
            folder: folder.clone(),
            generation,
            reply: tx,
        }) {
            self.opening = None;
            self.notify("the review worker is gone — restart the app");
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
                self.notify(err);
                cx.notify();
            }
            _ => {
                self.notify("the project open was lost — try again");
                cx.notify();
            }
        }
    }

    /// A project landed (§6.2): build the Project page around it and hand
    /// the whole stack to it — there is no way back to whatever was open
    /// before. The recents entry is written by the Recent page.
    pub fn project_opened(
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
            self.notify("the window closed underneath us");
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

    /// The Settings screen wrote a valid config (§6.6): reload it (env
    /// overrides still win at runtime, §5.6) and re-check the gate — when
    /// the gate was what held the app on Settings, lift it and continue
    /// with the normal startup flow (§6.1).
    pub fn config_saved(&mut self, cx: &mut Context<Self>) {
        match config::load() {
            Ok((config, path)) => {
                self.config = config;
                self.config_path = path;
            }
            Err(err) => self.notify(format!("cannot reload the config: {err}")),
        }
        self.gate_missing = config::missing_fields(&self.config);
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

    /// Theme policy (§3): the Settings screen persisted the choice; this
    /// applies it — an explicit choice wins, with none the app follows the
    /// system appearance.
    pub fn apply_theme_pref(&self, name: Option<&str>, cx: &mut Context<Self>) {
        match name {
            Some(name) => apply_theme(name, cx),
            None => {
                let _ = self.window_handle.update(cx, |_view, window, cx| {
                    gpui_kit::component::Theme::sync_system_appearance(Some(window), cx);
                    boost_active_row_contrast(cx);
                });
            }
        }
        cx.notify();
    }

    /// Theme policy (§3): an explicit Settings choice wins; with none, the
    /// app follows the system appearance. The Linux wayland backend reads
    /// the color scheme via xdg-desktop-portal and fires the window's
    /// appearance observers whenever it flips — the observer below keeps
    /// the two in step for as long as the app runs.
    pub fn watch_system_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_kit::component::{Theme, theme::ThemeRegistry};
        // A saved theme that no longer exists in the registry is stale:
        // fall back to the system rather than render an unknown theme.
        let pinned = self
            .settings
            .read(cx)
            .ui
            .theme
            .as_deref()
            .filter(|name| ThemeRegistry::global(cx).themes().contains_key(*name))
            .map(str::to_owned);
        if let Some(name) = pinned {
            apply_theme(&name, cx);
        } else {
            self.settings
                .update(cx, |settings, _| settings.ui.theme = None);
            Theme::sync_system_appearance(Some(window), cx);
            boost_active_row_contrast(cx);
        }
        let weak = self.weak.clone();
        let subscription = window.observe_window_appearance(move |window, cx| {
            entity::with_weak(weak.as_ref(), cx, |app, cx| {
                if app.settings.read(cx).ui.theme.is_none() {
                    Theme::sync_system_appearance(Some(window), cx);
                    boost_active_row_contrast(cx);
                }
            });
        });
        self.subscriptions.push(subscription);
    }

    // ------------------------------------------------------------------
    // Window chrome
    // ------------------------------------------------------------------

    /// `Rediff {repo folder name}` once a project is open (§3 #1).
    fn set_title(&self, name: &str, cx: &mut Context<Self>) {
        let _ = self.window_handle.update(cx, move |_view, window, _cx| {
            window.set_window_title(&format!("Rediff {name}"));
        });
    }
}

/// Queue a toast from anywhere holding the root's weak handle — the
/// screens' handlers live outside a render and have no window.
pub fn toast(
    weak: Option<&WeakEntity<RediffApp>>,
    message: impl Into<String>,
    cx: &mut impl AppContext,
) {
    let message = message.into();
    entity::with_weak(weak, cx, |app, _| app.notify(message));
}

/// Queue an info toast — the auto-dismissing sibling of `toast`, for
/// hints that should not pile up on screen.
pub fn toast_info(
    weak: Option<&WeakEntity<RediffApp>>,
    message: impl Into<String>,
    cx: &mut impl AppContext,
) {
    let message = message.into();
    entity::with_weak(weak, cx, |app, _| app.notify_info(message));
}

/// Queue a success toast — for confirmations like "N comments copied".
pub fn toast_success(
    weak: Option<&WeakEntity<RediffApp>>,
    message: impl Into<String>,
    cx: &mut impl AppContext,
) {
    let message = message.into();
    entity::with_weak(weak, cx, |app, _| app.notify_success(message));
}

/// Apply a registered theme by name: swap it into its mode's slot and
/// switch mode — the registry lookup and the swap are the whole mechanism.
fn apply_theme(name: &str, cx: &mut gpui_kit::App) {
    use gpui_kit::component::{Theme, ThemeMode, theme::ThemeRegistry};
    let Some(theme) = ThemeRegistry::global(cx).themes().get(name).cloned() else {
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

/// The stock theme tints the selected list row so faintly (~20% opaque) it
/// barely reads against the background; raise the opacity so the chunk under
/// review is obviously the active one. `Theme::update` keeps colors, tokens,
/// and the Base projection in step and refreshes every window.
fn boost_active_row_contrast(cx: &mut gpui_kit::App) {
    use gpui_kit::component::Theme;
    Theme::update(cx, |theme| {
        theme.list_active.a = 0.6;
    });
}

impl Render for RediffApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Drain queued notifications (worker replies land without a Window).
        while let Some(note) = self.notifications.pop_front() {
            window.push_notification(note, cx);
        }

        // A project open is in flight: loading takes the whole content
        // area over the stack (§6.1).
        let opening_name = self.opening.as_deref().map(entity::display_name);
        let stack = self.stack.clone();

        // The sidebar rides beside the content; the diff viewer and the
        // startup gate hide it (see `sidebar_page`).
        let project_open = self.current_project.is_some();
        let sidebar = self
            .sidebar_page(cx)
            .map(|page| ui::sidebar::render(self.weak.as_ref(), page, project_open, cx));

        div()
            .size_full()
            // The theme's background paints the whole window — without it
            // the platform default (white) shows through every unpainted
            // surface (§3: system colors, light or dark).
            .bg(cx.theme().background)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|_, _: &Quit, _window, cx| {
                cx.quit();
            }))
            .on_action(cx.listener(|this, _: &FocusBranchSearch, _window, cx| {
                // The search input belongs to the Project page; the root
                // only knows which page is on top.
                if let Some(project) = this.current_page::<ProjectScreen>(cx) {
                    project.update(cx, ProjectScreen::focus_search);
                }
            }))
            .child(
                h_flex()
                    .size_full()
                    .when_some(sidebar, gpui_kit::ParentElement::child)
                    .child(
                        // The content column fills the row beside the
                        // sidebar — `h_flex` centers its children on the
                        // cross axis, so the height is explicit.
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .when(self.opening.is_some(), |this| {
                                this.child(loading_pane(opening_name, cx))
                            })
                            .when(self.opening.is_none(), |this| {
                                // No transition configured: pages switch
                                // on the spot, exactly as the hand-rolled
                                // enum used to.
                                this.child(
                                    NavStack::new(&stack)
                                        .size_full()
                                        .overflow_hidden()
                                        .item(|page, _, _| page.into_any_element()),
                                )
                            }),
                    ),
            )
    }
}

/// The centered loading pane: spinner + a line of text (§5.2).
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
