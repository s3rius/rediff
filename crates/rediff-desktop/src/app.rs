//! The root view (§5.1): the screen state machine, the shared config and
//! UI settings, the notification hub, and the theme policy. Per-screen
//! state and behavior live on the screen entities (`screens/`); the root
//! owns what crosses screens — transitions, live-apply, config writes —
//! and mediates between them.

use std::{collections::VecDeque, path::PathBuf};

use gpui_kit::{
    AnyWindowHandle, App, Context, Entity, FocusHandle, Focusable as _, Render, Subscription,
    WeakEntity, Window, div, prelude::*,
    component::{
        ActiveTheme as _, WindowExt as _, h_flex, notification::Notification, spinner::Spinner,
        v_flex,
    },
};
use rediff_core::RediffConfig;

use crate::{
    config,
    screens::{
        project::ProjectScreen,
        recent::RecentScreen,
        review::ReviewScreen,
        settings::{SettingsScreen, SettingsTab},
    },
    settings::{DiffModePref, UiSettings},
    ui,
    worker::{self, WorkerHandle},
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

/// The screens (§5.1). Settings is reachable from every screen, and back
/// returns to the one Settings was opened from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Recent,
    Project,
    Review,
    Settings,
}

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

    pub(crate) ui: UiSettings,

    // Navigation.
    pub(crate) screen: Screen,
    settings_from: Option<Screen>,

    /// The folder argument from argv (§6.1), if any.
    folder_arg: Option<PathBuf>,

    // The screens (§5.1): each owns its state; the root mediates the
    // transitions. Project and Review exist only while their screen was
    // reached.
    recent: Entity<RecentScreen>,
    project: Option<Entity<ProjectScreen>>,
    review: Option<Entity<ReviewScreen>>,
    settings: Entity<SettingsScreen>,

    worker: WorkerHandle,
    /// Notifications queued outside a render (worker replies land in async
    /// contexts with no `Window`) — drained at the top of every render.
    notifications: VecDeque<Notification>,
}

impl RediffApp {
    pub fn new(
        folder_arg: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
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
        let ui = UiSettings::load();

        // The screens are built with the window at hand; their weak
        // handles arrive through `set_weak` right after construction.
        let recent = cx.new(|_cx| RecentScreen::new(worker.clone()));
        let settings = cx.new(|cx| SettingsScreen::new(&config, &ui, None, window, cx));

        let mut app = Self {
            weak: None,
            window_handle,
            focus_handle,
            subscriptions: Vec::new(),
            config_path,
            config,
            gate_missing: Vec::new(),
            gate_blocking: false,
            ui,
            screen: Screen::Recent,
            settings_from: None,
            folder_arg,
            recent,
            project: None,
            review: None,
            settings,
            worker,
            notifications: VecDeque::new(),
        };
        if let Some(err) = load_error {
            app.notify(format!("cannot load the config: {err}"));
        }
        app
    }

    /// The weak handle, set by the opener right after construction — and
    /// propagated to the screens that exist already (the others are built
    /// later, once it is set).
    pub fn set_weak(&mut self, weak: WeakEntity<Self>, cx: &mut Context<Self>) {
        self.weak = Some(weak.clone());
        self.recent
            .update(cx, |recent, _| recent.set_weak(weak.clone()));
        self.settings
            .update(cx, |settings, _| settings.set_weak(weak));
    }

    /// Post-construction startup (§6.1): the gate check and the argv
    /// folder open. Both run after `set_weak`, so the screens can reach
    /// the root by then.
    pub fn startup(&mut self, cx: &mut Context<Self>) {
        // The startup gate (§3 #10): an incomplete LLM config opens into
        // Settings → LLM and blocks progress until it validates. Quit
        // stays available from the menu at all times.
        self.gate_missing = config::missing_fields(&self.config);
        if !self.gate_missing.is_empty() {
            self.screen = Screen::Settings;
            self.settings
                .update(cx, |settings, cx| settings.set_tab(SettingsTab::Llm, cx));
            self.gate_blocking = true;
        } else if let Some(folder) = self.folder_arg.clone() {
            // A folder argument opens that project directly (§6.1); the
            // Recent view shows the opening state meanwhile.
            self.recent
                .update(cx, |recent, cx| recent.dispatch_open_project(folder, cx));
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

    // ------------------------------------------------------------------
    // Navigation
    // ------------------------------------------------------------------

    /// Menu → Settings (§6.5): remember where we came from so back works.
    pub fn goto_settings(&mut self, cx: &mut Context<Self>) {
        if self.screen != Screen::Settings {
            self.settings_from = Some(self.screen);
        }
        self.screen = Screen::Settings;
        cx.notify();
    }

    /// Settings' back button: return to the previous screen. While the
    /// gate is blocking there is nowhere to return to (§6.1).
    pub fn settings_back(&mut self, cx: &mut Context<Self>) {
        if self.gate_blocking {
            return;
        }
        self.screen = self.settings_from.take().unwrap_or(Screen::Recent);
        cx.notify();
    }

    pub fn set_settings_tab(&self, tab: SettingsTab, cx: &mut Context<Self>) {
        self.settings.update(cx, |settings, cx| settings.set_tab(tab, cx));
    }

    // ------------------------------------------------------------------
    // Opening projects (§6.1, §6.2)
    // ------------------------------------------------------------------

    /// Menu → Open… / the Recent view's button: the directory picker.
    /// Takes a weak handle (the picker fires from plain click handlers);
    /// spawning needs only an immutable app context.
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
                app.update(cx, |app, cx| {
                    app.recent.update(cx, |recent, cx| {
                        recent.dispatch_open_project(folder, cx);
                    });
                });
            }
        })
        .detach();
    }

    /// A project landed (§6.2): build the Project screen around it,
    /// navigate, and title the window. The recents entry is already
    /// written — the Recent screen owns that store.
    pub fn project_opened(
        &mut self,
        folder: PathBuf,
        info: worker::ProjectInfo,
        cx: &mut Context<Self>,
    ) {
        let weak = self.weak.clone();
        let window_handle = self.window_handle;
        let worker = self.worker.clone();
        let created = self.window_handle.update(cx, move |_view, window, cx| {
            cx.new(|cx| {
                ProjectScreen::new(
                    weak,
                    folder.clone(),
                    info.repo_root.clone(),
                    &info.branches,
                    info.current.as_deref(),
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
        self.project = Some(project);
        self.screen = Screen::Project;
        self.update_title(cx);
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Review (§6.3, §6.4)
    // ------------------------------------------------------------------

    /// A branch was clicked (or Enter pressed): start a review session on
    /// a fresh [`ReviewScreen`] — checkout → default branch → merge-base →
    /// fetch → split run on the worker (§5.4); the screen owns the
    /// session and its generation guard.
    pub fn review_branch(&mut self, branch: &str, cx: &mut Context<Self>) {
        let Some(repo) = self
            .project
            .as_ref()
            .map(|p| p.update(cx, |p, _| p.repo_root.clone()))
        else {
            return;
        };
        // One physical click reaches us twice (row on_click + the list's
        // Confirm); the second would queue a redundant job.
        if self
            .review
            .as_ref()
            .is_some_and(|r| r.update(cx, |r, _| r.loading && r.branch == branch))
        {
            return;
        }
        let mode = self.diff_mode();
        let weak = self.weak.clone();
        let window_handle = self.window_handle;
        let worker = self.worker.clone();
        let branch = branch.to_owned();
        let review = cx.new(|cx| ReviewScreen::new(weak, window_handle, worker, branch, mode, cx));
        let weak_self = review.downgrade();
        review.update(cx, |screen, _| screen.set_weak_self(weak_self));
        self.review = Some(review.clone());
        self.screen = Screen::Review;
        cx.notify();

        let config = self.config.clone();
        if !review.update(cx, |screen, cx| screen.start(repo, config, cx)) {
            self.review = None;
            self.screen = Screen::Project;
            self.notify("the review worker is gone — restart the app");
        }
    }

    /// Review header: back to the branch list (switching branches mid-split
    /// stays possible — §5.2).
    pub fn back_to_branches(&mut self, cx: &mut Context<Self>) {
        self.screen = Screen::Project;
        if let Some(project) = self.project.as_ref() {
            project.update(cx, ProjectScreen::refresh_branches);
        }
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Settings (§6.6)
    // ------------------------------------------------------------------

    /// Save the LLM form (§6.6): write the `[llm]` section, reload the
    /// config, and — when the startup gate was what held us here — let the
    /// app proceed once the fields validate. The form side lives on the
    /// Settings screen; this is the shared-config write.
    pub fn save_llm_config(
        &mut self,
        api_type: &str,
        base_url: &str,
        model: &str,
        api_key: &str,
        reasoning: &str,
        cx: &mut Context<Self>,
    ) {
        // Validation mirrors the gate (§5.6): all three non-empty.
        let mut missing = Vec::new();
        if base_url.is_empty() {
            missing.push("base_url");
        }
        if api_key.is_empty() {
            missing.push("api_key");
        }
        if model.is_empty() {
            missing.push("model");
        }
        if !missing.is_empty() {
            self.notify(format!(
                "the LLM is not configured (missing: {}) — fill them in to continue",
                missing.join(", ")
            ));
            cx.notify();
            return;
        }

        if let Err(err) = config::save_llm(
            &self.config_path,
            api_type,
            base_url,
            reasoning,
            api_key,
            model,
        ) {
            self.notify(format!("cannot save the config: {err}"));
            cx.notify();
            return;
        }

        // Reload: env overrides still win at runtime (§5.6).
        match config::load() {
            Ok((config, path)) => {
                self.config = config;
                self.config_path = path;
            }
            Err(err) => self.notify(format!("cannot reload the config: {err}")),
        }
        self.gate_missing = config::missing_fields(&self.config);
        if self.gate_blocking && self.gate_missing.is_empty() {
            // The gate lifts: run the normal startup flow (§6.1).
            self.gate_blocking = false;
            if let Some(folder) = self.folder_arg.clone() {
                self.recent.update(cx, |recent, cx| {
                    recent.dispatch_open_project(folder, cx);
                });
            } else {
                self.screen = Screen::Recent;
            }
        }
        cx.notify();
    }

    /// UI settings (§6.6): apply immediately, persist immediately.
    pub fn set_diff_mode(&mut self, mode: DiffModePref, cx: &mut Context<Self>) {
        self.ui.diff_mode = mode;
        self.ui.save();
        // Live-apply to a running review.
        if let Some(review) = self.review.as_ref() {
            let mode = self.diff_mode();
            review.update(cx, |review, cx| review.apply_diff_mode(mode, cx));
        }
        cx.notify();
    }

    pub fn set_syntax_highlight(&mut self, on: bool, cx: &mut Context<Self>) {
        self.ui.syntax_highlight = on;
        self.ui.save();
        cx.notify();
    }

    pub fn set_theme(&mut self, name: Option<String>, cx: &mut Context<Self>) {
        self.ui.theme = name;
        self.ui.save();
        match self.ui.theme.as_deref() {
            Some(name) => apply_theme(name, cx),
            // Back to "Default": follow the system appearance again.
            None => {
                let _ = self.window_handle.update(cx, |_view, window, cx| {
                    gpui_kit::component::Theme::sync_system_appearance(Some(window), cx);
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
            .ui
            .theme
            .as_deref()
            .filter(|name| ThemeRegistry::global(cx).themes().contains_key(*name));
        if let Some(name) = pinned {
            apply_theme(name, cx);
        } else {
            self.ui.theme = None;
            Theme::sync_system_appearance(Some(window), cx);
        }
        let weak = self.weak.clone();
        let subscription = window.observe_window_appearance(move |window, cx| {
            if let Some(app) = weak.as_ref().and_then(WeakEntity::upgrade) {
                app.update(cx, |app, cx| {
                    if app.ui.theme.is_none() {
                        Theme::sync_system_appearance(Some(window), cx);
                    }
                });
            }
        });
        self.subscriptions.push(subscription);
    }

    const fn diff_mode(&self) -> gpui_kit::component::diff::DiffMode {
        match self.ui.diff_mode {
            DiffModePref::Unified => gpui_kit::component::diff::DiffMode::Unified,
            DiffModePref::Split => gpui_kit::component::diff::DiffMode::Split,
        }
    }

    // ------------------------------------------------------------------
    // Window chrome
    // ------------------------------------------------------------------

    /// `Rediff {repo folder name}` once a project is open (§3 #1).
    fn update_title(&self, cx: &mut Context<Self>) {
        let title = self.project.as_ref().map_or_else(
            || "Rediff".to_owned(),
            |project| {
                let folder = project.update(cx, |p, _| p.folder.clone());
                let name = folder.file_name().map_or_else(
                    || folder.to_string_lossy().to_string(),
                    |name| name.to_string_lossy().to_string(),
                );
                format!("Rediff {name}")
            },
        );
        let _ = self
            .window_handle
            .update(cx, |_view, window, _cx| {
                window.set_window_title(&title);
            });
    }

    fn focus_branch_search(&self, cx: &mut Context<Self>) {
        if self.screen != Screen::Project {
            return;
        }
        let Some(project) = self.project.as_ref() else {
            return;
        };
        let search = project.update(cx, |p, _| p.search.clone());
        let _ = self.window_handle.update(cx, |_view, window, cx| {
            search.read(cx).focus_handle(cx).focus(window, cx);
        });
    }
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
}

impl Render for RediffApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Drain queued notifications (worker replies land without a Window).
        while let Some(note) = self.notifications.pop_front() {
            window.push_notification(note, cx);
        }

        // The opening state lives on the Recent screen; the loading pane
        // takes the whole content area while it is set (§6.1).
        let opening = self.recent.update(cx, |recent, _| recent.opening().cloned());
        let opening_name = opening
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().to_string());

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
                this.focus_branch_search(cx);
            }))
            .child(
                v_flex()
                    .size_full()
                    // The three-dot menu lives top-left on every screen.
                    .child(
                        h_flex()
                            .px_2()
                            .py_1()
                            .flex_none()
                            .when_some(self.weak.clone(), |this, weak| {
                                this.child(ui::menu::menu_button(&weak))
                            }),
                    )
                    .when(opening.is_some(), |this| {
                        this.child(loading_pane(opening_name, cx))
                    })
                    .when(opening.is_none(), |this| {
                        this.child(match self.screen {
                            Screen::Recent => {
                                crate::views::recent_view::render(&self.recent, self.weak.clone(), cx)
                                    .into_any_element()
                            }
                            Screen::Project => {
                                crate::views::project_view::render(self.project.as_ref(), cx)
                                    .into_any_element()
                            }
                            Screen::Review => {
                                crate::views::review_view::render(
                                    self.review.as_ref(),
                                    self.ui.syntax_highlight,
                                    self.weak.clone(),
                                    cx,
                                )
                                .into_any_element()
                            }
                            Screen::Settings => {
                                crate::views::settings_view::render(self, &self.settings, cx)
                                    .into_any_element()
                            }
                        })
                    }),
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