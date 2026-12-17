//! The root view: the screen state machine (§5.1), the three-dot menu on
//! every screen, and the notification hub. Everything else hangs off the
//! state this file owns.

use std::{collections::VecDeque, path::PathBuf};

use gpui_kit::{
    AnyWindowHandle, App, Context, Entity, FocusHandle, Focusable as _, Render, Subscription,
    WeakEntity, Window, div, prelude::*,
    component::{
        ActiveTheme as _, WindowExt as _, h_flex, input::InputEvent, input::InputState,
        list::ListState, notification::Notification, spinner::Spinner, v_flex,
    },
};
use rediff_core::RediffConfig;

use crate::{
    config,
    recent::RecentStore,
    settings::{DiffModePref, UiSettings},
    ui,
    views::{
        project_view::{BranchListDelegate, ProjectState},
        review_view::ReviewState,
        settings_view::SettingsForm,
    },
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

/// The screens (§5.1). Settings is reachable from every screen, and back
/// returns to the one Settings was opened from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Recent,
    Project,
    Review,
    Settings,
}

/// Which settings tab is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    Llm,
    Ui,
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
    pub(crate) settings_tab: SettingsTab,
    settings_from: Option<Screen>,
    pub(crate) settings_form: Option<SettingsForm>,

    /// The folder argument from argv (§6.1), if any.
    folder_arg: Option<PathBuf>,
    /// A project open is in flight: the UI shows its loading state.
    pub(crate) opening: Option<PathBuf>,

    pub(crate) recent: RecentStore,
    pub(crate) project: Option<ProjectState>,
    pub(crate) review: Option<ReviewState>,

    worker: WorkerHandle,
    /// Stamps every dispatched job; results for superseded generations are
    /// ignored (§5.4).
    generation: u64,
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
        let mut app = Self {
            weak: None,
            window_handle: window.window_handle(),
            focus_handle,
            subscriptions: Vec::new(),
            config_path: PathBuf::new(),
            config: config::defaults(),
            gate_missing: Vec::new(),
            gate_blocking: false,
            ui: UiSettings::load(),
            screen: Screen::Recent,
            settings_tab: SettingsTab::Llm,
            settings_from: None,
            settings_form: None,
            folder_arg: folder_arg.clone(),
            opening: None,
            recent: RecentStore::load(),
            project: None,
            review: None,
            worker: worker::spawn(),
            generation: 0,
            notifications: VecDeque::new(),
        };

        // Config: the CLI-compatible loader (§5.6). A load failure is a
        // notification, not a crash — the defaults stand in, and the gate
        // (if it bites) sends the user to Settings to fix it.
        match config::load() {
            Ok((config, path)) => {
                app.config = config;
                app.config_path = path;
            }
            Err(err) => {
                app.config_path = config::config_path().unwrap_or_default();
                app.notify(format!("cannot load the config: {err}"));
            }
        }

        // The settings form is built once, with the window at hand.
        let form = SettingsForm::build(&app, window, cx);
        app.subscribe_settings_form(&form, cx);
        app.settings_form = Some(form);

        // The startup gate (§3 #10): an incomplete LLM config opens into
        // Settings → LLM and blocks progress until it validates. Quit
        // stays available from the menu at all times.
        app.gate_missing = config::missing_fields(&app.config);
        if !app.gate_missing.is_empty() {
            app.screen = Screen::Settings;
            app.settings_tab = SettingsTab::Llm;
            app.gate_blocking = true;
        } else if let Some(folder) = folder_arg {
            // A folder argument opens that project directly (§6.1); the
            // Recent view shows the opening state meanwhile.
            app.opening = Some(folder.clone());
            app.dispatch_open_project(folder, cx);
        }

        app
    }

    /// The weak handle, set by the opener right after construction.
    pub fn set_weak(&mut self, weak: WeakEntity<Self>) {
        self.weak = Some(weak);
    }

    // ------------------------------------------------------------------
    // Notifications (§6.7)
    // ------------------------------------------------------------------

    /// Queue an error notification. The render drain pushes it through the
    /// window's notification layer.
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

    pub fn set_settings_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        self.settings_tab = tab;
        cx.notify();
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
                app.update(cx, |app, cx| app.dispatch_open_project(folder, cx));
            }
        })
        .detach();
    }

    /// Kick the worker at `folder`: repo-root check, branch list, current
    /// marker (§5.3). On success the Project view takes over; on failure
    /// the app stays where it is and notifies (§6.2).
    pub(crate) fn dispatch_open_project(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.opening = Some(folder.clone());
        cx.notify();

        let (tx, rx) = futures::channel::oneshot::channel();
        if !self
            .worker
            .send(worker::Job::OpenProject {
                folder: folder.clone(),
                generation,
                reply: tx,
            })
        {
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
            Some(Outcome::Project(Ok(info))) => self.setup_project(folder, info, true, cx),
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

    /// Build the Project view state from the worker's answer. `fresh`
    /// distinguishes a newly opened project (review dropped, recents and
    /// title updated) from a branch-list refresh after a checkout.
    fn setup_project(
        &mut self,
        folder: PathBuf,
        info: worker::ProjectInfo,
        fresh: bool,
        cx: &mut Context<Self>,
    ) {
        let delegate =
            BranchListDelegate::new(self.weak.clone(), &info.branches, info.current.as_deref());
        let created = self.window_handle.update(cx, |_view, window, cx| {
            let search = cx.new(|cx| {
                let mut input = InputState::new(window, cx);
                input.set_placeholder("Search branches…", window, cx);
                input
            });
            let list = cx.new(|cx| ListState::new(delegate, window, cx));
            (search, list)
        });
        let Ok((search, list)) = created else {
            self.notify("the window closed underneath us");
            return;
        };

        // Search wiring: every change re-filters the branch list instantly
        // (§6.3). The subscriptions die with the ProjectState they belong to.
        let search_sub = cx.subscribe(
            &search,
            |app, input, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    app.on_search_changed(&input, cx);
                }
            },
        );
        // List activation: Enter confirms the selected branch; clicks are
        // handled by the rows themselves.
        let list_sub = cx.subscribe(
            &list,
            |app,
             _list,
             ev: &gpui_kit::component::list::ListEvent,
             cx| {
                if let gpui_kit::component::list::ListEvent::Confirm(ix) = ev
                    && let Some(branch) = app.branch_at(ix.row, cx)
                {
                    app.review_branch(branch, cx);
                }
            },
        );

        if fresh {
            self.recent.open(folder.clone());
            self.review = None;
        }
        self.project = Some(ProjectState {
            folder,
            repo_root: info.repo_root,
            search,
            list,
            _subs: vec![search_sub, list_sub],
        });
        self.screen = Screen::Project;
        self.update_title(cx);
        cx.notify();
    }

    /// Re-read the branch list + current marker — after a checkout, or
    /// whenever the Project view is re-entered (§6.3).
    fn refresh_branches(&mut self, cx: &Context<Self>) {
        let Some(repo) = self.project.as_ref().map(|p| p.repo_root.clone()) else {
            return;
        };
        self.generation += 1;
        let generation = self.generation;
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self
            .worker
            .send(worker::Job::RefreshBranches {
                repo,
                generation,
                reply: tx,
            })
        {
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(app) = this.upgrade() {
                app.update(cx, |app, cx| {
                    // Stale (a newer job took over): ignore.
                    if generation != app.generation {
                        return;
                    }
                    let Some(folder) = app.project.as_ref().map(|p| p.folder.clone()) else {
                        return;
                    };
                    match outcome {
                        Some(Outcome::Project(Ok(info))) => {
                            app.setup_project(folder, info, false, cx);
                        }
                        Some(Outcome::Project(Err(err))) => app.notify(err),
                        _ => {}
                    }
                });
            }
        })
        .detach();
    }

    fn on_search_changed(&self, input: &Entity<InputState>, cx: &mut Context<Self>) {
        let Some(project) = self.project.as_ref() else {
            return;
        };
        let text = input.read(cx).value().to_string();
        let list = project.list.clone();
        // `set_query` needs the window; the entity read needed the app
        // context — both arrive here.
        let _ = self.window_handle.update(cx, |_view, window, cx| {
            list.update(cx, |list, cx| list.set_query(text.trim(), window, cx));
        });
    }

    /// The branch name at filtered row `row`, if any.
    fn branch_at(&self, row: usize, cx: &gpui_kit::App) -> Option<String> {
        self.project
            .as_ref()
            .and_then(|p| p.list.read(cx).delegate().branch_at(row))
    }

    // ------------------------------------------------------------------
    // Review (§6.3, §6.4)
    // ------------------------------------------------------------------

    /// A branch was clicked (or Enter pressed): checkout → default branch
    /// → merge-base → fetch → split, on the worker (§5.4). Switching
    /// branches mid-split supersedes the running job; stale results are
    /// ignored by the generation counter.
    pub fn review_branch(&mut self, branch: String, cx: &mut Context<Self>) {
        let Some(repo) = self.project.as_ref().map(|p| p.repo_root.clone()) else {
            return;
        };
        // One physical click reaches us twice (row on_click + the list's
        // Confirm); the second would queue a redundant job.
        if self
            .review
            .as_ref()
            .is_some_and(|r| r.loading && r.branch == branch)
        {
            return;
        }
        self.generation += 1;
        let generation = self.generation;

        // The diff state lives for the whole review session: one retained
        // entity, `set_files` on every chunk change (§4.4).
        let mode = self.diff_mode();
        let diff_state =
            cx.new(|cx| gpui_kit::component::diff::DiffState::new(Vec::new(), cx).with_mode(mode));
        self.review = Some(ReviewState {
            branch: branch.clone(),
            loading: true,
            iteration: None,
            selected_chunk: 0,
            last_installed_chunk: 0,
            diff_state,
            chunks_list: None,
            files_list: None,
            files_collapsed: false,
            chunks_collapsed: false,
            chunk_sub: None,
            files_sub: None,
        });
        self.screen = Screen::Review;
        cx.notify();

        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::Review {
            repo,
            branch,
            config: self.config.clone(),
            generation,
            reply: tx,
        }) {
            self.review = None;
            self.screen = Screen::Project;
            self.notify("the review worker is gone — restart the app");
            return;
        }

        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(app) = this.upgrade() {
                app.update(cx, |app, cx| app.on_review_outcome(generation, outcome, cx));
            }
        })
        .detach();
    }

    fn on_review_outcome(
        &mut self,
        generation: u64,
        outcome: Option<Outcome>,
        cx: &mut Context<Self>,
    ) {
        // Stale results are ignored (§5.4): a newer branch took over.
        if generation != self.generation {
            return;
        }
        let Some(review) = self.review.as_mut() else {
            return;
        };
        review.loading = false;
        match outcome {
            Some(Outcome::Review(Ok(iteration))) => {
                review.iteration = Some(iteration);
                review.selected_chunk = 0;
                self.install_chunk(cx);
                self.rebuild_chunks_list(cx);
            }
            Some(Outcome::Review(Err(err))) => self.notify(err),
            _ => self.notify("the review was lost — try again"),
        }
        cx.notify();
    }

    /// Parse the selected chunk's diff and install it into the retained
    /// [`DiffState`](gpui_kit::component::diff::DiffState); rebuild the
    /// files sidebar around it (§6.4). Parse errors notify; the review
    /// stays.
    fn install_chunk(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((chunk_diff, diff_state)) = self.review.as_ref().and_then(|review| {
            let chunk = review
                .iteration
                .as_ref()
                .and_then(|iteration| iteration.stack.get(review.selected_chunk))?;
            Some((chunk.diff.clone(), review.diff_state.clone()))
        }) else {
            return false;
        };

        let files = match gpui_kit::component::diff::DiffFile::parse(&chunk_diff) {
            Ok(files) => files,
            Err(err) => {
                self.notify(format!("cannot render the diff: {err}"));
                return false;
            }
        };
        let mode = self.diff_mode();
        diff_state.update(cx, |state, cx| {
            state.set_mode(mode, cx);
            state.set_files(files, cx);
        });
        if let Some(review) = self.review.as_mut() {
            review.last_installed_chunk = review.selected_chunk;
        }

        self.rebuild_files_list(cx);
        true
    }

    /// (Re)build the chunk list: stack order, position number + title
    /// (§5.2). Only rebuilt when a fresh iteration arrives — selecting
    /// another chunk updates the delegate's highlight in place, because we
    /// may be inside this very list's confirm event and replacing it
    /// mid-emit would drop it under our feet.
    fn rebuild_chunks_list(&mut self, cx: &mut Context<Self>) {
        let Some(review) = self.review.as_mut() else {
            return;
        };
        let titles: Vec<String> = review
            .iteration
            .as_ref()
            .map_or_default(|iteration| {
                iteration
                    .stack
                    .iter()
                    .map(|chunk| chunk.title.clone())
                    .collect()
            });
        let delegate = crate::views::review_view::ChunkListDelegate::new(
            self.weak.clone(),
            titles,
            review.selected_chunk,
        );
        let created = self.window_handle.update(cx, |_view, window, cx| {
            cx.new(|cx| ListState::new(delegate, window, cx))
        });
        if let Ok(list) = created {
            review.chunk_sub = Some(cx.subscribe(
                &list,
                |app, _list, ev: &gpui_kit::component::list::ListEvent, cx| {
                    // Selection moves with arrow keys *and* clicks (Select),
                    // Enter confirms (Confirm): both mean "review this
                    // chunk" (§6.4), so both swap the diff and file list.
                    match ev {
                        gpui_kit::component::list::ListEvent::Confirm(ix)
                        | gpui_kit::component::list::ListEvent::Select(ix) => {
                            app.select_chunk(ix.row, cx);
                        }
                        // ESC deselects; the reviewed chunk stays.
                        gpui_kit::component::list::ListEvent::Cancel => {}
                    }
                },
            ));
            review.chunks_list = Some(list);
        }
    }

    /// (Re)build the files sidebar: the current chunk's parsed files
    /// (§6.4). Row click scrolls the diff to the file's header.
    fn rebuild_files_list(&mut self, cx: &mut Context<Self>) {
        let Some(review) = self.review.as_ref() else {
            return;
        };
        let files: Vec<crate::views::review_view::FileRow> = review
            .diff_state
            .read(cx)
            .files()
            .iter()
            .map(crate::views::review_view::FileRow::from_diff_file)
            .collect();
        // Mutate the retained list in place. Swapping the `ListState`
        // entity never reliably re-bound the pane's List element (the
        // sidebar froze on the first chunk's files while every other pane
        // updated), whereas delegate mutation + notify repaints — the same
        // mechanism that keeps the chunk highlight in step.
        if let Some(list) = review.files_list.clone() {
            list.update(cx, |list, cx| {
                list.delegate_mut().set_files(files);
                cx.notify();
            });
            return;
        }
        let delegate =
            crate::views::review_view::FileListDelegate::new(self.weak.clone(), files);
        let created = self.window_handle.update(cx, |_view, window, cx| {
            cx.new(|cx| ListState::new(delegate, window, cx))
        });
        if let Ok(list) = created {
            let sub = cx.subscribe(
                &list,
                |app, _list, ev: &gpui_kit::component::list::ListEvent, cx| {
                    if let gpui_kit::component::list::ListEvent::Confirm(ix) = ev
                        && let Some(path) = app.file_path_at(ix.row, cx)
                    {
                        app.scroll_to_file(&path, cx);
                    }
                },
            );
            let review = self.review.as_mut().expect("checked above");
            review.files_sub = Some(sub);
            review.files_list = Some(list);
        }
    }

    /// The file path at files-sidebar row `row`, if any.
    fn file_path_at(&self, row: usize, cx: &gpui_kit::App) -> Option<String> {
        self.review.as_ref().and_then(|review| {
            review
                .files_list
                .as_ref()
                .and_then(|list| list.read(cx).delegate().path_at(row))
                .map(str::to_owned)
        })
    }

    /// Select a chunk row: re-install its diff (§6.4).
    pub fn select_chunk(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(chunk_count) = self
            .review
            .as_ref()
            .and_then(|r| r.iteration.as_ref())
            .map(|iteration| iteration.stack.len())
        else {
            return;
        };
        let current = self
            .review
            .as_ref()
            .map_or(usize::MAX, |r| r.selected_chunk);
        if index >= chunk_count || index == current {
            return;
        }
        let previous_installed = self
            .review
            .as_ref()
            .map_or(index, |r| r.last_installed_chunk);
        if let Some(review) = self.review.as_mut() {
            review.selected_chunk = index;
        }
        // Highlight in place — see `rebuild_chunks_list` for why the list
        // entity itself is not replaced here.
        if let Some(list) = self
            .review
            .as_ref()
            .and_then(|r| r.chunks_list.clone())
        {
            list.update(cx, |list, cx| {
                list.delegate_mut().selected = index;
                cx.notify();
            });
        }
        if !self.install_chunk(cx) {
            // The chunk's diff failed to parse: the notification already
            // fired, and §6.7 says stay put — so the highlight goes back
            // to the chunk whose content is on screen instead of pointing
            // at a chunk we could not install.
            if let Some(review) = self.review.as_mut() {
                review.selected_chunk = previous_installed;
            }
            if let Some(list) = self
                .review
                .as_ref()
                .and_then(|r| r.chunks_list.clone())
            {
                list.update(cx, |list, cx| {
                    list.delegate_mut().selected = previous_installed;
                    cx.notify();
                });
            }
        }
        cx.notify();
    }

    /// A files-sidebar row: scroll the diff to that file's header (§6.4).
    pub fn scroll_to_file(&self, path: &str, cx: &mut Context<Self>) {
        let Some(review) = self.review.as_ref() else {
            return;
        };
        let diff_state = review.diff_state.clone();
        let path = path.to_owned();
        diff_state.update(cx, move |state, cx| state.scroll_to_file(&path, cx));
    }

    /// Review header: back to the branch list (switching branches mid-split
    /// stays possible — §5.2).
    pub fn back_to_branches(&mut self, cx: &mut Context<Self>) {
        self.screen = Screen::Project;
        self.refresh_branches(cx);
        cx.notify();
    }

    pub fn toggle_files_collapsed(&mut self, cx: &mut Context<Self>) {
        if let Some(review) = self.review.as_mut() {
            review.files_collapsed = !review.files_collapsed;
        }
        cx.notify();
    }

    pub fn toggle_chunks_collapsed(&mut self, cx: &mut Context<Self>) {
        if let Some(review) = self.review.as_mut() {
            review.chunks_collapsed = !review.chunks_collapsed;
        }
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Settings (§6.6)
    // ------------------------------------------------------------------

    fn subscribe_settings_form(&mut self, form: &SettingsForm, cx: &mut Context<Self>) {
        // Provider & reasoning: remembered on the form, read on save.
        let provider_sub = cx.subscribe(&form.api_type_select, {
            |app, _e, ev: &gpui_kit::component::select::SelectEvent<crate::views::settings_view::OptionDelegate>, _cx| {
                if let gpui_kit::component::select::SelectEvent::Confirm(Some(value)) = ev
                    && let Some(form) = app.settings_form.as_mut()
                {
                    form.api_type.clone_from(value);
                }
            }
        });
        let reasoning_sub = cx.subscribe(&form.reasoning_select, {
            |app, _e, ev: &gpui_kit::component::select::SelectEvent<crate::views::settings_view::OptionDelegate>, _cx| {
                if let gpui_kit::component::select::SelectEvent::Confirm(Some(value)) = ev
                    && let Some(form) = app.settings_form.as_mut()
                {
                    form.reasoning.clone_from(value);
                }
            }
        });
        // Theme & diff mode: applied and persisted immediately.
        let theme_sub = cx.subscribe(
            &form.theme_select,
            |app, _e, ev: &gpui_kit::component::select::SelectEvent<crate::views::settings_view::OptionDelegate>, cx| {
                if let gpui_kit::component::select::SelectEvent::Confirm(Some(value)) = ev {
                    app.set_theme(
                        if value.is_empty() {
                            None
                        } else {
                            Some(value.clone())
                        },
                        cx,
                    );
                }
            },
        );
        let diff_mode_sub = cx.subscribe(
            &form.diff_mode_select,
            |app, _e, ev: &gpui_kit::component::select::SelectEvent<crate::views::settings_view::OptionDelegate>, cx| {
                if let gpui_kit::component::select::SelectEvent::Confirm(Some(value)) = ev {
                    let mode = match value.as_str() {
                        "split" => DiffModePref::Split,
                        _ => DiffModePref::Unified,
                    };
                    app.set_diff_mode(mode, cx);
                }
            },
        );
        self.subscriptions
            .extend([provider_sub, reasoning_sub, theme_sub, diff_mode_sub]);
    }

    /// Save the LLM form (§6.6): write the `[llm]` section, reload the
    /// config, and — when the startup gate was what held us here — let the
    /// app proceed once the fields validate.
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
                self.dispatch_open_project(folder, cx);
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
            let diff_state = review.diff_state.clone();
            let mode = self.diff_mode();
            diff_state.update(cx, |state, cx| state.set_mode(mode, cx));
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
            if let Some(app) = weak.as_ref().and_then(gpui_kit::WeakEntity::upgrade) {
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
                let name = project
                    .folder
                    .file_name()
                    .map_or_else(|| project.folder.to_string_lossy().to_string(), |name| name.to_string_lossy().to_string());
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
        let search = project.search.clone();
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
                    .when(self.opening.is_some(), |this| {
                        // A project open is in flight: loading takes the
                        // whole content area (§6.1).
                        let name = self
                            .opening
                            .as_deref()
                            .and_then(|path| path.file_name())
                            .map(|name| name.to_string_lossy().to_string());
                        this.child(loading_pane(name, cx))
                    })
                    .when(self.opening.is_none(), |this| {
                        this.child(match self.screen {
                            Screen::Recent => {
                                crate::views::recent_view::render(self, cx).into_any_element()
                            }
                            Screen::Project => {
                                crate::views::project_view::render(self).into_any_element()
                            }
                            Screen::Review => {
                                crate::views::review_view::render(self, cx).into_any_element()
                            }
                            Screen::Settings => {
                                crate::views::settings_view::render(self, cx).into_any_element()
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