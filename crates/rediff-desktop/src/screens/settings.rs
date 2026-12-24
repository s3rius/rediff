//! The Settings screen: the LLM configuration form and the global UI
//! settings. The screen owns the form's pending values — what the fields
//! hold until Save writes them to the config file — and performs the
//! saves. The persisted UI settings live on the root (every screen reads
//! them); this screen is the surface that edits them. Only genuinely
//! cross-screen effects travel to the root: the theme swap, the config
//! reload + gate re-check, and the toasts.

use std::collections::HashMap;

use futures::{StreamExt as _, channel::oneshot};
use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, IntoElement, Render, SharedString, WeakEntity,
    Window,
    component::{
        ActiveTheme as _, IconName, Sizable as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Input, InputState},
        setting::{
            NumberFieldOptions, SelectIndex, SettingField, SettingGroup, SettingItem, SettingPage,
            Settings, SettingsState,
        },
        theme::ThemeRegistry,
        v_flex,
    },
    div,
    prelude::*,
    rems,
};
use rediff_core::config::{ContextMode, LLMApiType, LSPConfig, RediffConfig};
use rig::completion::Effort as Reasoning;
use secrecy::ExposeSecret as _;

use crate::{
    app::{RediffApp, Toast},
    config::{self, LspServerDraft},
    entity, github_auth,
    settings::{DiffModePref, TestsFilter},
    update::{self, CheckOutcome, InstallTarget, UpdateView},
};

/// The LLM form's pending values: what the fields hold until Save writes
/// them to the config file. The screen outlives its place on the stack,
/// so unsaved edits survive navigation.
pub struct LlmForm {
    pub api_type: LLMApiType,
    pub reasoning: Reasoning,
    pub base_url: String,
    pub model: String,
    pub context_mode: ContextMode,
}

impl LlmForm {
    fn from_config(config: &RediffConfig) -> Self {
        Self {
            api_type: config.llm.api_type,
            reasoning: config.llm.reasoning,
            base_url: config.llm.base_url.clone(),
            model: config.llm.model.clone(),
            context_mode: config.llm.context_mode,
        }
    }
}

/// The provider and reasoning options the dropdowns offer, in menu
/// order: (variant, label). The dropdown round-trips the variant's
/// config spelling ([`api_type_str`] / [`reasoning_str`]).
const API_TYPE_OPTIONS: [(LLMApiType, &str); 2] = [
    (LLMApiType::OpenAI, "OpenAI"),
    // The core's spelling is `Anthropic` (sic) — the serde name is
    // `"anthropic"`, the same one `config.default.toml` ships.
    (LLMApiType::Anthropic, "Anthropic"),
];
const REASONING_OPTIONS: [(Reasoning, &str); 6] = [
    (Reasoning::Minimal, "Minimal"),
    (Reasoning::Low, "Low"),
    (Reasoning::Medium, "Medium"),
    (Reasoning::High, "High"),
    (Reasoning::XHigh, "XHigh"),
    (Reasoning::Max, "Max"),
];
const CONTEXT_MODE_OPTIONS: [(ContextMode, &str); 2] = [
    (ContextMode::Minimal, "Minimal"),
    (ContextMode::Full, "Full"),
];

/// The provider as its config spelling — the serde rename the TOML uses.
/// [`api_type_spelling_matches_serde`] pins it to the derive.
const fn api_type_str(api_type: LLMApiType) -> &'static str {
    match api_type {
        LLMApiType::OpenAI => "openai",
        LLMApiType::Anthropic => "anthropic",
    }
}

fn api_type_from(spelling: &str) -> LLMApiType {
    match spelling {
        "anthropic" => LLMApiType::Anthropic,
        _ => LLMApiType::OpenAI,
    }
}

/// The reasoning level as its config spelling — the serde rename the
/// TOML uses. [`reasoning_spelling_matches_serde`] pins it to the derive.
fn reasoning_str(reasoning: Reasoning) -> &'static str {
    reasoning.as_str()
}

fn reasoning_from(spelling: &str) -> Reasoning {
    match spelling {
        "minimal" => Reasoning::Minimal,
        "medium" => Reasoning::Medium,
        "high" => Reasoning::High,
        "xhigh" => Reasoning::XHigh,
        "max" => Reasoning::Max,
        _ => Reasoning::Low,
    }
}

/// The context mode as its config spelling — the serde rename the TOML
/// uses. [`context_mode_spelling_matches_serde`] pins it to the derive.
const fn context_mode_str(context_mode: ContextMode) -> &'static str {
    match context_mode {
        ContextMode::Minimal => "minimal",
        ContextMode::Full => "full",
    }
}

fn context_mode_from(spelling: &str) -> ContextMode {
    match spelling {
        "full" => ContextMode::Full,
        _ => ContextMode::Minimal,
    }
}

/// The LSP timeouts form's pending values: what the fields hold until
/// Save writes them to the config file. Same lifecycle as [`LlmForm`].
pub struct LspTimeoutsForm {
    pub startup_secs: f64,
    pub request_secs: f64,
}

impl LspTimeoutsForm {
    const fn from_config(config: &RediffConfig) -> Self {
        Self {
            startup_secs: config.lsp_timeouts.startup_secs,
            request_secs: config.lsp_timeouts.request_secs,
        }
    }
}

/// The readiness-warmup form's pending values: the probe timings the
/// Language servers page edits, held until Save writes the
/// `[lsp_warmup]` section. Same lifecycle as [`LlmForm`].
pub struct LspWarmupForm {
    pub timeout_secs: f64,
    pub probe_timeout_secs: f64,
    pub probe_delay_secs: f64,
    pub symbolless_rounds: usize,
}

impl LspWarmupForm {
    const fn from_config(config: &RediffConfig) -> Self {
        Self {
            timeout_secs: config.lsp_warmup.timeout_secs,
            probe_timeout_secs: config.lsp_warmup.probe_timeout_secs,
            probe_delay_secs: config.lsp_warmup.probe_delay_secs,
            symbolless_rounds: config.lsp_warmup.symbolless_rounds,
        }
    }
}

/// One language server's editable fields as plain strings — the
/// source of truth the Servers editor saves from. Each field's text is
/// a flat spelling of its list or map: `cmd` space-separated, the
/// extension and marker lists comma-separated, `language_ids` a comma
/// separated list of `extension=language` pairs.
struct ServerDraft {
    name: String,
    cmd: String,
    file_extensions: String,
    root_markers: String,
    language_ids: String,
    /// Whether this server's section is open in the editor.
    expanded: bool,
    /// The five input widgets, materialized the first time the section
    /// opens and dropped (after flushing back into the strings) when it
    /// closes — a collapsed server holds no entities.
    inputs: Option<ServerInputs>,
}

/// The five input widgets of one [`ServerDraft`], materialized on
/// expand. The entities outlive the section's collapse only until the
/// next flush; the draft's strings stay the source of truth.
#[derive(Clone)]
struct ServerInputs {
    name: Entity<InputState>,
    cmd: Entity<InputState>,
    file_extensions: Entity<InputState>,
    root_markers: Entity<InputState>,
    language_ids: Entity<InputState>,
}

impl ServerInputs {
    /// Build the five widgets seeded from a draft's flat strings.
    fn materialize(
        name: &str,
        cmd: &str,
        file_extensions: &str,
        root_markers: &str,
        language_ids: &str,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) -> Self {
        Self {
            name: new_input(window, cx, name),
            cmd: new_input(window, cx, cmd),
            file_extensions: new_input(window, cx, file_extensions),
            root_markers: new_input(window, cx, root_markers),
            language_ids: new_input(window, cx, language_ids),
        }
    }
}

/// A plain input entity seeded with `value` — the server editor's
/// building block.
fn new_input(window: &mut Window, cx: &mut gpui_kit::App, value: &str) -> Entity<InputState> {
    cx.new(|cx| {
        let mut input = InputState::new(window, cx);
        input.set_value(value.to_owned(), window, cx);
        input
    })
}

impl ServerDraft {
    /// A draft seeded from a config entry, its fields spelled flat.
    fn from_config(name: &str, config: &LSPConfig) -> Self {
        Self {
            name: name.to_owned(),
            cmd: config.cmd.join(" "),
            file_extensions: config.file_extensions.join(", "),
            root_markers: config.root_markers.join(", "),
            language_ids: {
                let mut pairs: Vec<String> = config
                    .language_ids
                    .iter()
                    .map(|(ext, lang)| format!("{ext}={lang}"))
                    .collect();
                pairs.sort();
                pairs.join(", ")
            },
            expanded: false,
            inputs: None,
        }
    }

    /// A blank draft for the Add-server row.
    const fn blank() -> Self {
        Self {
            name: String::new(),
            cmd: String::new(),
            file_extensions: String::new(),
            root_markers: String::new(),
            language_ids: String::new(),
            expanded: true,
            inputs: None,
        }
    }

    /// Read the materialized widgets back into the strings — a draft's
    /// text always mirrors what its inputs hold while they exist.
    fn flush_inputs(&mut self, cx: &gpui_kit::App) {
        if let Some(inputs) = &self.inputs {
            self.name = inputs.name.read(cx).value().to_string();
            self.cmd = inputs.cmd.read(cx).value().to_string();
            self.file_extensions = inputs.file_extensions.read(cx).value().to_string();
            self.root_markers = inputs.root_markers.read(cx).value().to_string();
            self.language_ids = inputs.language_ids.read(cx).value().to_string();
        }
    }
}

/// The GitHub sign-in state the page shows: signed out, a device flow
/// mid-flight (the codes waiting to be typed), or signed in — carrying
/// the login the account goes by. No credential is typed anywhere:
/// the flow issues it and the store keeps it. The page snapshots the
/// state per frame, so it clones.
#[derive(Clone)]
enum GithubAuthView {
    /// No stored sign-in: the page offers the sign-in.
    SignedOut,
    /// The device-code request is on its way; the page waits for the
    /// codes to land.
    Starting,
    /// GitHub issued the codes; the reviewer is typing them at the
    /// verification URI while the poll runs.
    Waiting {
        user_code: String,
        verification_uri: String,
    },
    /// A stored sign-in stands — the pull-request list reads with it.
    SignedIn { login: Option<String> },
}

pub struct SettingsScreen {
    /// Set by the root right after construction; the config save and the
    /// toasts travel through it.
    weak: Option<WeakEntity<RediffApp>>,
    /// The screen's own handle, set right after construction — the view's
    /// field closures reach the form through it.
    weak_self: Option<WeakEntity<Self>>,
    /// The LLM form's pending values: Save persists them.
    llm_form: LlmForm,
    /// The LSP timeouts form's pending values: Save persists them.
    timeouts_form: LspTimeoutsForm,
    /// The readiness-warmup form's pending values: Save persists them.
    warmup_form: LspWarmupForm,
    /// The server editor's drafts: the effective server list (the
    /// built-in defaults merged with the user's config), sorted by name.
    /// Each draft materializes its input widgets when its section opens.
    servers: Vec<ServerDraft>,
    /// The API-key input — its own entity because the settings component's
    /// built-in input field cannot mask; Save reads it.
    api_key: Entity<InputState>,
    /// The GitHub sign-in state the page shows: seeded from the store
    /// at construction, driven by the sign-in's events after.
    github_auth: GithubAuthView,
    /// The update check's state the About page shows: idle until the
    /// page's button (or a failed install) drives it.
    update: UpdateView,
    /// The settings component's interaction state, owned here so the
    /// root can stand the component up at a page from outside — the
    /// command palette's sub-menu entries select one through it.
    settings_state: Entity<SettingsState>,
}

impl SettingsScreen {
    pub fn new(
        config: &RediffConfig,
        weak: Option<WeakEntity<RediffApp>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let llm_form = LlmForm::from_config(config);
        let timeouts_form = LspTimeoutsForm::from_config(config);
        let warmup_form = LspWarmupForm::from_config(config);
        let api_key = cx.new(|cx| {
            let mut input = InputState::new(window, cx).masked(true);
            input.set_value(config.llm.api_key.expose_secret().to_owned(), window, cx);
            input
        });
        // The GitHub sign-in stands (or does not) in its own store —
        // the config file holds no credential.
        let github_auth = github_auth::load().map_or(GithubAuthView::SignedOut, |auth| {
            GithubAuthView::SignedIn { login: auth.login }
        });
        // The effective list: the merge already folded the defaults in —
        // the editor shows exactly what the app would run with. Sorted by
        // name so the rows do not shuffle between opens (the map's
        // iteration order is random).
        let mut servers: Vec<ServerDraft> = config
            .lsp
            .iter()
            .map(|(name, server)| ServerDraft::from_config(name, server))
            .collect();
        servers.sort_by(|a, b| a.name.cmp(&b.name));
        // The component's interaction state: owned here so the root can
        // select a page from outside — the command palette's entries.
        let settings_state = cx.new(|cx| SettingsState::new(window, cx));
        Self {
            weak,
            weak_self: None,
            llm_form,
            timeouts_form,
            warmup_form,
            servers,
            api_key,
            github_auth,
            update: UpdateView::Idle,
            settings_state,
        }
    }

    /// Stand the settings up at the page `page_ix` — the command
    /// palette's sub-menu entries reach it through the root. The
    /// component reads the state whenever it renders next, so this
    /// works whether or not the page stands on top already.
    pub fn select_page(&self, page_ix: usize, cx: &mut Context<Self>) {
        let state = self.settings_state.clone();
        state.update(cx, |state, cx| {
            state.set_selected_index(
                SelectIndex {
                    page_ix,
                    group_ix: None,
                },
                cx,
            );
        });
    }

    /// Test-only: the page the component stands on, for tests asserting
    /// a page selection.
    #[cfg(test)]
    pub(crate) fn selected_page_ix(&self, cx: &gpui_kit::App) -> usize {
        self.settings_state.read(cx).selected_index().page_ix
    }

    /// The root's handle, propagated when the root sets its own.
    pub fn set_weak(&mut self, weak: WeakEntity<RediffApp>) {
        self.weak = Some(weak);
    }

    /// The screen's own handle, set right after construction.
    pub fn set_weak_self(&mut self, weak: WeakEntity<Self>) {
        self.weak_self = Some(weak);
    }

    /// Save the LLM form: validate (the same list the startup gate
    /// checks), write the `[llm]` section, then let the root reload the
    /// config and re-check the gate.
    pub fn save_llm(&self, cx: &mut Context<Self>) {
        let base_url = self.llm_form.base_url.clone();
        let model = self.llm_form.model.clone();
        let api_key = self.api_key.read(cx).value().to_string();

        let missing = config::missing_llm_fields(&base_url, &api_key, &model);
        if !missing.is_empty() {
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                format!(
                    "the LLM is not configured (missing: {}) — fill them in to continue",
                    missing.join(", ")
                ),
                cx,
            );
            cx.notify();
            return;
        }

        entity::with_weak(self.weak.as_ref(), cx, |root, cx| {
            if let Err(err) = config::save_llm(
                &root.config_path,
                self.llm_form.api_type,
                &base_url,
                self.llm_form.reasoning,
                &api_key,
                &model,
                self.llm_form.context_mode,
            ) {
                root.notify(Toast::Error, format!("cannot save the config: {err}"), cx);
                return;
            }
            root.config_saved(cx);
        });
        cx.notify();
    }

    /// Save the LSP timeouts form: validate (positive, finite), write the
    /// `[lsp_timeouts]` section, then let the root reload the config —
    /// the open sessions' splitters rebuild with the new timeouts on the
    /// next split.
    pub fn save_lsp_timeouts(&self, cx: &mut Context<Self>) {
        let startup = self.timeouts_form.startup_secs;
        let request = self.timeouts_form.request_secs;
        let valid = startup.is_finite() && startup > 0.0 && request.is_finite() && request > 0.0;
        if !valid {
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the timeouts must be positive numbers of seconds",
                cx,
            );
            cx.notify();
            return;
        }

        entity::with_weak(self.weak.as_ref(), cx, |root, cx| {
            if let Err(err) = config::save_lsp_timeouts(&root.config_path, startup, request) {
                root.notify(Toast::Error, format!("cannot save the config: {err}"), cx);
                return;
            }
            root.config_saved(cx);
        });
        cx.notify();
    }

    /// The sign-in button: start the device flow — the thread runs the
    /// poll, its events drain into the page's state, and the root
    /// re-fetches the open project's pull requests once the sign-in
    /// stands. A sign-in already running speaks for itself.
    pub fn start_github_sign_in(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.github_auth, GithubAuthView::SignedOut) {
            return;
        }
        self.github_auth = GithubAuthView::Starting;
        let events = github_auth::start_sign_in();
        Self::drain_sign_in(events, cx);
        cx.notify();
    }

    /// The sign-out button: forget the stored sign-in — the
    /// pull-request list reads with no credential until the next
    /// sign-in.
    pub fn sign_out_github(&mut self, cx: &mut Context<Self>) {
        github_auth::clear();
        self.github_auth = GithubAuthView::SignedOut;
        crate::app::toast(
            self.weak.as_ref(),
            Toast::Info,
            "the GitHub sign-in is forgotten",
            cx,
        );
        entity::with_weak(self.weak.as_ref(), cx, |root, cx| {
            root.refresh_project_pull_requests(cx);
        });
        cx.notify();
    }

    /// Drain a sign-in attempt's events into the page's state: the
    /// prompt lands the user code on the screen, the ending carries the
    /// stored sign-in (or the reason there is none), and a sign-in
    /// that stands lets the root refresh whatever it unlocks.
    fn drain_sign_in(
        mut events: futures::channel::mpsc::UnboundedReceiver<github_auth::SignInEvent>,
        cx: &Context<Self>,
    ) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            while let Some(event) = events.next().await {
                let Some(screen) = this.upgrade() else {
                    break;
                };
                let live = screen.update(cx, |screen, cx| {
                    match event {
                        github_auth::SignInEvent::Prompt {
                            user_code,
                            verification_uri,
                        } => {
                            screen.github_auth = GithubAuthView::Waiting {
                                user_code,
                                verification_uri,
                            };
                            cx.notify();
                        }
                        github_auth::SignInEvent::Finished(result) => match result {
                            Ok(auth) => {
                                let login = auth.login.clone();
                                screen.github_auth = GithubAuthView::SignedIn { login: auth.login };
                                crate::app::toast(
                                    screen.weak.as_ref(),
                                    Toast::Success,
                                    login.map_or_else(
                                        || "signed in to GitHub".to_owned(),
                                        |login| format!("signed in to GitHub as @{login}"),
                                    ),
                                    cx,
                                );
                                // The sign-in unlocks the pull-request
                                // list: the open project re-fetches it
                                // now.
                                entity::with_weak(screen.weak.as_ref(), cx, |root, cx| {
                                    root.refresh_project_pull_requests(cx);
                                });
                            }
                            Err(message) => {
                                screen.github_auth = GithubAuthView::SignedOut;
                                crate::app::toast(screen.weak.as_ref(), Toast::Error, message, cx);
                            }
                        },
                    }
                    true
                });
                if !live {
                    break;
                }
            }
        })
        .detach();
    }

    /// The About page's check button: ask GitHub now — the cache does
    /// not stand in the way of an on-the-spot check. A check already
    /// running (or an install under way) speaks for itself.
    pub fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.update,
            UpdateView::Checking | UpdateView::Installing { .. }
        ) {
            return;
        }
        self.update = UpdateView::Checking;
        let rx = update::start_check(false);
        Self::drain_check(rx, cx);
        cx.notify();
    }

    /// Drain one check's answer into the page's state: the verdict
    /// lands on the Updates row, and the toast carries it beyond the
    /// page. An available update reads the install target once, here —
    /// the render itself never touches the disk.
    fn drain_check(rx: oneshot::Receiver<Result<CheckOutcome, String>>, cx: &Context<Self>) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx
                .await
                .unwrap_or_else(|_| Err("the update check ended without an answer".to_owned()));
            let Some(screen) = this.upgrade() else {
                return;
            };
            screen.update(cx, |screen, cx| match outcome {
                Ok(CheckOutcome::UpToDate) => {
                    screen.update = UpdateView::UpToDate;
                    crate::app::toast(
                        screen.weak.as_ref(),
                        Toast::Success,
                        format!("rediff {} is up to date", update::current_version()),
                        cx,
                    );
                }
                Ok(CheckOutcome::Available {
                    latest,
                    release_url,
                }) => {
                    let target = update::install_target();
                    screen.update = UpdateView::Available {
                        latest: latest.clone(),
                        release_url,
                        target,
                    };
                    crate::app::toast(
                        screen.weak.as_ref(),
                        Toast::Info,
                        format!("{latest} is available — the row below installs it"),
                        cx,
                    );
                }
                Err(message) => {
                    screen.update = UpdateView::Failed(message.clone());
                    crate::app::toast(screen.weak.as_ref(), Toast::Error, message, cx);
                }
            });
        })
        .detach();
    }

    /// The About page's install button: replace the app in place where
    /// the install site is the app's own to write. The running version
    /// stands until the restart — every replacement lands beside it.
    pub fn install_update(&mut self, cx: &mut Context<Self>) {
        let UpdateView::Available { latest, .. } = self.update.clone() else {
            return;
        };
        self.update = UpdateView::Installing {
            latest: latest.clone(),
        };
        let rx = update::start_install(latest);
        Self::drain_install(rx, cx);
        cx.notify();
    }

    /// Drain one install's answer: the landed version stands on the
    /// Updates row — the restart picks it up — and the failure names
    /// itself in the toast.
    fn drain_install(rx: oneshot::Receiver<Result<String, String>>, cx: &Context<Self>) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx
                .await
                .unwrap_or_else(|_| Err("the update install ended without an answer".to_owned()));
            let Some(screen) = this.upgrade() else {
                return;
            };
            screen.update(cx, |screen, cx| match outcome {
                Ok(version) => {
                    screen.update = UpdateView::Installed {
                        version: version.clone(),
                    };
                    crate::app::toast(
                        screen.weak.as_ref(),
                        Toast::Success,
                        format!("rediff {version} is installed — restart rediff to run it"),
                        cx,
                    );
                }
                Err(message) => {
                    screen.update = UpdateView::Failed(message.clone());
                    crate::app::toast(screen.weak.as_ref(), Toast::Error, message, cx);
                }
            });
        })
        .detach();
    }

    /// Save the warmup form: validate (the timings finite and not
    /// negative, the rounds at least one), write the `[lsp_warmup]`
    /// section, then let the root reload the config — the open sessions'
    /// probes pick up the new timings on the next query.
    pub fn save_lsp_warmup(&self, cx: &mut Context<Self>) {
        let warmup = &self.warmup_form;
        let valid = warmup.timeout_secs.is_finite()
            && warmup.timeout_secs >= 0.0
            && warmup.probe_timeout_secs.is_finite()
            && warmup.probe_timeout_secs >= 0.0
            && warmup.probe_delay_secs.is_finite()
            && warmup.probe_delay_secs >= 0.0
            && warmup.symbolless_rounds >= 1;
        if !valid {
            self.toast_error(
                "the warmup timings must be non-negative numbers of seconds, \
                 and the symbol-less rounds at least one",
                cx,
            );
            cx.notify();
            return;
        }

        entity::with_weak(self.weak.as_ref(), cx, |root, cx| {
            if let Err(err) = config::save_lsp_warmup(
                &root.config_path,
                warmup.timeout_secs,
                warmup.probe_timeout_secs,
                warmup.probe_delay_secs,
                warmup.symbolless_rounds,
            ) {
                root.notify(Toast::Error, format!("cannot save the config: {err}"), cx);
                return;
            }
            root.config_saved(cx);
        });
        cx.notify();
    }

    /// Save the server editor: flush every open section's widgets back
    /// into its draft, parse and validate all drafts, write the whole
    /// `[lsp]` table (marked `lsp_managed`, so the built-in defaults do
    /// not merge back into it), then let the root reload the config —
    /// the open sessions rebuild their servers on the next review.
    pub fn save_servers(&mut self, cx: &mut Context<Self>) {
        // The inputs are the live source while a section is open: flush
        // them back into the drafts' strings first.
        for draft in &mut self.servers {
            draft.flush_inputs(cx);
        }

        let mut drafts = Vec::with_capacity(self.servers.len());
        for draft in &self.servers {
            match server_draft(draft) {
                Ok(parsed) => {
                    if drafts
                        .iter()
                        .any(|other: &LspServerDraft| other.name == parsed.name)
                    {
                        self.toast_error(
                            format!("two servers are both named `{}`", parsed.name),
                            cx,
                        );
                        return;
                    }
                    drafts.push(parsed);
                }
                Err(message) => {
                    self.toast_error(message, cx);
                    return;
                }
            }
        }

        entity::with_weak(self.weak.as_ref(), cx, |root, cx| {
            if let Err(err) = config::save_lsp_servers(&root.config_path, &drafts) {
                root.notify(Toast::Error, format!("cannot save the config: {err}"), cx);
                return;
            }
            root.config_saved(cx);
        });
        cx.notify();
    }

    /// A toast through the root's handle — the screens' shared complaint
    /// channel.
    fn toast_error(&self, message: impl Into<String>, cx: &mut Context<Self>) {
        crate::app::toast(self.weak.as_ref(), Toast::Error, message, cx);
    }
}

impl Render for SettingsScreen {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The config path and the gate status live with the root;
        // snapshot the pieces this view needs as owned values. The root
        // handle is always set before the first render; the fallback
        // stands in rather than panic.
        let (config_path, gate_status) = entity::read_weak(self.weak.as_ref(), cx, |root| {
            let gate_status = if root.gate_missing.is_empty() {
                "The LLM is configured — the gate is open.".to_owned()
            } else {
                format!(
                    "Not configured yet (missing: {}) — the app stays here until it validates.",
                    root.gate_missing.join(", ")
                )
            };
            (root.config_path.to_string_lossy().to_string(), gate_status)
        })
        .unwrap_or_else(|| (String::new(), String::new()));

        v_flex()
            .size_full()
            .p_4()
            .gap_4()
            .child(
                h_flex().flex_none().items_center().child(
                    div()
                        .text_lg()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .child("Settings"),
                ),
            )
            // Five pages: the search box would match a handful of
            // settings — leave it out (the component's own guidance for
            // small sets).
            .child(
                div().flex_1().min_h_0().child(
                    Settings::new("rediff-settings")
                        .searchable(false)
                        .state(&self.settings_state)
                        .pages(vec![
                            llm_page(
                                self.weak_self.as_ref(),
                                &self.api_key,
                                config_path,
                                gate_status,
                                cx,
                            ),
                            github_page(self.weak_self.as_ref(), cx),
                            language_servers_page(self.weak_self.as_ref(), cx),
                            ui_page(self.weak.as_ref(), cx),
                            about_page(self.weak_self.as_ref(), cx),
                        ]),
                ),
            )
    }
}

/// The LLM configuration page: the provider, reasoning level, and
/// context mode, the connection fields with the config file and gate
/// status below them, and the Save row. The form's values stay pending
/// until Save writes them to the config file.
fn llm_page(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    api_key: &Entity<InputState>,
    config_path: String,
    gate_status: String,
    cx: &Context<SettingsScreen>,
) -> SettingPage {
    let muted = cx.theme().muted_foreground;
    SettingPage::new("LLM configuration")
        .icon(IconName::Bot)
        .default_open(true)
        .groups(vec![
            SettingGroup::new().title("Provider").items(vec![
                SettingItem::new(
                    "Provider",
                    form_dropdown(
                        weak_self,
                        option_pairs(&API_TYPE_OPTIONS, api_type_str),
                        |form| api_type_str(form.api_type).into(),
                        |form, val| form.api_type = api_type_from(&val),
                    ),
                )
                .description("The API family the endpoint speaks."),
                SettingItem::new(
                    "Reasoning level",
                    form_dropdown(
                        weak_self,
                        option_pairs(&REASONING_OPTIONS, reasoning_str),
                        |form| reasoning_str(form.reasoning).into(),
                        |form, val| form.reasoning = reasoning_from(&val),
                    ),
                )
                .description("How much the model reasons before answering."),
                SettingItem::new(
                    "Context mode",
                    form_dropdown(
                        weak_self,
                        option_pairs(&CONTEXT_MODE_OPTIONS, context_mode_str),
                        |form| context_mode_str(form.context_mode).into(),
                        |form, val| form.context_mode = context_mode_from(&val),
                    ),
                )
                .description(
                    "What each hunk contributes to the grouping prompt: its touched \
                     symbols (minimal), or the diff lines as well (full).",
                ),
            ]),
            SettingGroup::new()
                .title("Connection")
                .items(vec![
                    SettingItem::new(
                        "Base URL",
                        form_input(
                            weak_self,
                            |form| form.base_url.clone(),
                            |form, val| form.base_url = val,
                        ),
                    )
                    .description("The endpoint's root URL."),
                    SettingItem::new(
                        "Model",
                        form_input(
                            weak_self,
                            |form| form.model.clone(),
                            |form, val| {
                                form.model = val;
                            },
                        ),
                    )
                    .description("The model to run reviews with."),
                    SettingItem::new("API key", masked_field(api_key))
                        .description("The credential sent to the endpoint."),
                ])
                .footer(move |_window, _cx| {
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_sm()
                                .text_color(muted)
                                .child(format!("Config file: {config_path}")),
                        )
                        .child(div().text_sm().text_color(muted).child(gate_status.clone()))
                }),
            SettingGroup::new().item(save_item(weak_self)),
        ])
}

/// The language-servers page: the timeouts, the readiness-warmup knobs,
/// the server editor, and each section's Save row. The values stay
/// pending until Save writes them to the config file.
fn language_servers_page(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    cx: &Context<SettingsScreen>,
) -> SettingPage {
    let muted = cx.theme().muted_foreground;
    SettingPage::new("Language servers")
        .icon(IconName::Cpu)
        .description(
            "How long rediff waits for language servers to start and answer, \
             and which servers it knows.",
        )
        .groups(vec![
            SettingGroup::new().title("Timeouts").items(vec![
                SettingItem::new(
                    "Startup timeout (seconds)",
                    timeouts_number_field(
                        weak_self,
                        |form| form.startup_secs,
                        |form, val| form.startup_secs = val,
                    ),
                )
                .description(
                    "Time a server process gets to start and finish its initialize \
                     handshake — a cold rust-analyzer launch can take a while.",
                ),
                SettingItem::new(
                    "Request timeout (seconds)",
                    timeouts_number_field(
                        weak_self,
                        |form| form.request_secs,
                        |form, val| form.request_secs = val,
                    ),
                )
                .description(
                    "Time every request after startup gets; a server that exceeds it \
                     stops answering for the rest of the session.",
                ),
            ]),
            SettingGroup::new().item(save_timeouts_item(weak_self)),
            warmup_group(weak_self),
            SettingGroup::new().item(save_warmup_item(weak_self)),
            servers_group(weak_self, muted),
            SettingGroup::new().item(save_servers_item(weak_self)),
        ])
}

/// The readiness-warmup group: the probe's four timings — how long the
/// whole probe gets, how long one request within it gets, the pause
/// between probes, and how many clean-but-symbol-less rounds convince
/// the probe the file defines nothing.
fn warmup_group(weak_self: Option<&WeakEntity<SettingsScreen>>) -> SettingGroup {
    SettingGroup::new().title("Readiness warmup").items(vec![
        SettingItem::new(
            "Probe timeout (seconds)",
            warmup_number_field(
                weak_self,
                NumberFieldOptions {
                    min: 0.0,
                    max: 3600.0,
                    step: 0.5,
                },
                |form| form.timeout_secs,
                |form, val| form.timeout_secs = val,
            ),
        )
        .description(
            "Time the whole readiness probe gets before rediff stops holding \
             queries and lets them through to a possibly-empty answer.",
        ),
        SettingItem::new(
            "Per-probe timeout (seconds)",
            warmup_number_field(
                weak_self,
                NumberFieldOptions {
                    min: 0.0,
                    max: 300.0,
                    step: 0.5,
                },
                |form| form.probe_timeout_secs,
                |form, val| form.probe_timeout_secs = val,
            ),
        )
        .description(
            "Time a single probe request gets before it counts as \"not yet\" \
             rather than a failure — a server busy indexing may not answer.",
        ),
        SettingItem::new(
            "Probe delay (seconds)",
            warmup_number_field(
                weak_self,
                NumberFieldOptions {
                    min: 0.0,
                    max: 60.0,
                    step: 0.1,
                },
                |form| form.probe_delay_secs,
                |form, val| form.probe_delay_secs = val,
            ),
        )
        .description("Pause between probes — an index does not arrive between microseconds."),
        SettingItem::new(
            "Symbol-less rounds",
            warmup_number_field(
                weak_self,
                NumberFieldOptions {
                    min: 1.0,
                    max: 100.0,
                    step: 1.0,
                },
                |form| rounds_as_f64(form.symbolless_rounds),
                |form, val| form.symbolless_rounds = rounds_from_f64(val),
            ),
        )
        .description(
            "How many clean-but-symbol-less rounds in a row convince the probe \
             the file defines nothing to ask about.",
        ),
    ])
}

/// The GitHub page: the sign-in's state and the button that drives it —
/// signed out, the device flow's codes while they wait to be typed, or
/// the stored sign-in. No credential is typed or kept in the config
/// file: the flow issues it, the store keeps it.
fn github_page(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    cx: &Context<SettingsScreen>,
) -> SettingPage {
    let muted = cx.theme().muted_foreground;
    SettingPage::new("GitHub")
        .icon(IconName::Github)
        .description(
            "Sign in with GitHub to unlock the pull-request list on GitHub \
             repositories. The sign-in runs through GitHub's OAuth device flow.",
        )
        .groups(vec![github_account_group(weak_self, muted)])
}

/// The account group: the sign-in's state and the controls that drive
/// it — sign in while no sign-in stands, none while the device flow
/// runs, sign out while one stands. While the codes wait to be typed,
/// the verification URI and the user code stand on their own lines,
/// each with a copy control: gpui's labels are no more selectable
/// than this, so the buttons are how the reviewer carries the code to
/// the browser.
fn github_account_group(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    muted: gpui_kit::Hsla,
) -> SettingGroup {
    let weak = weak_self.cloned();
    SettingGroup::new()
        .title("Account")
        .item(SettingItem::render(move |_options, _window, cx| {
            // Snapshot the state once per frame — the element builds
            // from owned data, so the handlers can be 'static.
            let view = entity::read_weak(weak.as_ref(), cx, |screen| screen.github_auth.clone())
                .unwrap_or(GithubAuthView::SignedOut);

            match view {
                GithubAuthView::SignedOut => v_flex().gap_2().child(status_line(
                    "Not signed in",
                    Some(sign_in_button(weak.clone())),
                    muted,
                )),
                GithubAuthView::Starting => {
                    v_flex()
                        .gap_2()
                        .child(status_line("Starting the GitHub sign-in…", None, muted))
                }
                GithubAuthView::Waiting {
                    user_code,
                    verification_uri,
                } => v_flex()
                    .gap_2()
                    .child(status_line(
                        &format!("Visit {verification_uri} and enter the code"),
                        Some(copy_button(
                            verification_uri,
                            "Copy the verification URL",
                            "copy-github-uri",
                        )),
                        muted,
                    ))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .child(user_code.clone()),
                            )
                            .child(copy_button(
                                user_code,
                                "Copy the code",
                                "copy-github-user-code",
                            )),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child("Waiting for you to authorize…"),
                    ),
                GithubAuthView::SignedIn { login } => {
                    let status = login.map_or_else(
                        || "Signed in".to_owned(),
                        |login| format!("Signed in as @{login}"),
                    );
                    v_flex().gap_2().child(status_line(
                        &status,
                        Some(sign_out_button(weak.clone())),
                        muted,
                    ))
                }
            }
        }))
        .footer(move |_window, _cx| {
            v_flex()
                .gap_1()
                .child(div().text_sm().text_color(muted).child(
                    "The sign-in runs through GitHub's OAuth device flow: rediff asks \
                     GitHub for a code, the browser opens the verification page, and \
                     the poll lands an access token — kept in its own file under the \
                     config directory, never in the config file itself.",
                ))
        })
}

/// A row's standing shape: the status text and, when one stands, the
/// control beside it — status left, control right. The GitHub account
/// and the updates group both ride it.
fn status_line(status: &str, control: Option<Button>, muted: gpui_kit::Hsla) -> impl IntoElement {
    h_flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(div().text_sm().text_color(muted).child(status.to_owned()))
        .when_some(control, gpui_kit::ParentElement::child)
}

/// The sign-in button: starts the device flow through the screen's
/// handle.
fn sign_in_button(weak: Option<WeakEntity<SettingsScreen>>) -> Button {
    Button::new("sign-in-github")
        .label("Sign in with GitHub")
        .on_click(move |_, _, cx| {
            entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                screen.start_github_sign_in(cx);
            });
        })
}

/// The sign-out button: forgets the stored sign-in.
fn sign_out_button(weak: Option<WeakEntity<SettingsScreen>>) -> Button {
    Button::new("sign-out-github")
        .label("Sign out")
        .on_click(move |_, _, cx| {
            entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                screen.sign_out_github(cx);
            });
        })
}

/// A copy control: `text` onto the clipboard at one click. The
/// device flow's code and verification URL are labels gpui does not
/// select — the button is how they reach the reviewer's paste.
fn copy_button(text: String, tooltip: &'static str, id: &'static str) -> Button {
    Button::new(id)
        .ghost()
        .xsmall()
        .icon(IconName::Copy)
        .tooltip(tooltip)
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        })
}

/// A number input over one of the timeouts form's fields: the value and
/// set closures travel through the screen's handle. The set notifies —
/// the field reads the value at render time.
fn timeouts_number_field(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    read: fn(&LspTimeoutsForm) -> f64,
    write: fn(&mut LspTimeoutsForm, f64),
) -> SettingField<f64> {
    let weak_read = weak_self.cloned();
    let weak_write = weak_self.cloned();
    SettingField::number_input(
        NumberFieldOptions {
            min: 0.0,
            max: 3600.0,
            step: 0.5,
        },
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |screen| read(&screen.timeouts_form))
                .unwrap_or_default()
        },
        move |val: f64, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |screen, cx| {
                write(&mut screen.timeouts_form, val);
                cx.notify();
            });
        },
    )
}

/// The timeouts page's Save row: reads the form, writes the config
/// file, lets the root reload it and rebuild the open sessions.
fn save_timeouts_item(weak_self: Option<&WeakEntity<SettingsScreen>>) -> SettingItem {
    let weak = weak_self.cloned();
    SettingItem::render(move |options, _window, _cx| {
        // The render closure runs on every frame — the click handler
        // takes its own handle per run.
        let weak = weak.clone();
        h_flex().w_full().justify_end().child(
            Button::new("save-lsp-timeouts")
                .label("Save")
                .with_size(options.size())
                .on_click(move |_, _, cx| {
                    entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                        screen.save_lsp_timeouts(cx);
                    });
                }),
        )
    })
}

/// A number input over one of the warmup form's fields: the value and
/// set closures travel through the screen's handle. The rounds field is
/// a usize underneath; its read/write closures do the casting. The set
/// notifies — the field reads the value at render time.
fn warmup_number_field(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    options: NumberFieldOptions,
    read: fn(&LspWarmupForm) -> f64,
    write: fn(&mut LspWarmupForm, f64),
) -> SettingField<f64> {
    let weak_read = weak_self.cloned();
    let weak_write = weak_self.cloned();
    SettingField::number_input(
        options,
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |screen| read(&screen.warmup_form))
                .unwrap_or_default()
        },
        move |val: f64, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |screen, cx| {
                write(&mut screen.warmup_form, val);
                cx.notify();
            });
        },
    )
}

/// The number input's f64 into the form's usize round count. The field's
/// own bounds (1..=100) keep the value in range, so the cast can neither
/// truncate a meaningful amount nor flip the sign; the clamp stands in
/// for the bounds check the number field already performs.
#[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
fn rounds_from_f64(val: f64) -> usize {
    let rounds = val as usize;
    rounds.max(1)
}

/// The form's usize round count as the number input's f64. A round
/// count never comes close to the precision f64 loses (its mantissa
/// covers 2^53), so the cast is exact in practice.
#[allow(clippy::cast_precision_loss)]
const fn rounds_as_f64(rounds: usize) -> f64 {
    rounds as f64
}

/// The warmup group's Save row: reads the form, writes the config file,
/// lets the root reload it.
fn save_warmup_item(weak_self: Option<&WeakEntity<SettingsScreen>>) -> SettingItem {
    let weak = weak_self.cloned();
    SettingItem::render(move |options, _window, _cx| {
        let weak = weak.clone();
        h_flex().w_full().justify_end().child(
            Button::new("save-lsp-warmup")
                .label("Save")
                .with_size(options.size())
                .on_click(move |_, _, cx| {
                    entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                        screen.save_lsp_warmup(cx);
                    });
                }),
        )
    })
}

/// The servers group's Save row: flushes the open widgets, parses and
/// validates every draft, writes the whole `[lsp]` table, lets the root
/// reload it and rebuild the open sessions.
fn save_servers_item(weak_self: Option<&WeakEntity<SettingsScreen>>) -> SettingItem {
    let weak = weak_self.cloned();
    SettingItem::render(move |options, _window, _cx| {
        let weak = weak.clone();
        h_flex().w_full().justify_end().child(
            Button::new("save-servers")
                .label("Save servers")
                .with_size(options.size())
                .on_click(move |_, _, cx| {
                    entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                        screen.save_servers(cx);
                    });
                }),
        )
    })
}

/// One server row's render-time snapshot: everything the row's element
/// needs, owned so the click handlers can be 'static. The inputs travel
/// as entity clones — cheap handles; the entities themselves stay on the
/// draft.
struct ServerRow {
    index: usize,
    name: String,
    expanded: bool,
    inputs: Option<ServerInputs>,
}

/// The servers group: every effective server (the built-in defaults
/// merged with the user's config), each a collapsed row that opens into
/// its five editable fields, plus the Add-server row. The footer spells
/// out the managed-list tradeoff.
fn servers_group(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    muted: gpui_kit::Hsla,
) -> SettingGroup {
    let weak = weak_self.cloned();
    SettingGroup::new()
        .title("Servers")
        .item(SettingItem::render(move |_options, _window, cx| {
            // Snapshot the list once per frame: the rows' click handlers
            // are 'static, so they travel through weak handles and row
            // indices.
            let rows: Vec<ServerRow> = entity::read_weak(weak.as_ref(), cx, |screen| {
                screen
                    .servers
                    .iter()
                    .enumerate()
                    .map(|(index, draft)| ServerRow {
                        index,
                        name: draft.name.clone(),
                        expanded: draft.expanded,
                        inputs: draft.inputs.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();

            let mut list = v_flex().gap_2();
            for row in rows {
                // The widgets materialize in the toggle and add handlers;
                // rendering only reads what exists. A row that is open
                // without widgets (never in practice) renders its header
                // alone.
                list = list.child(server_row(
                    row.index,
                    &row.name,
                    row.expanded,
                    row.inputs.as_ref(),
                    muted,
                    weak.clone(),
                ));
            }
            list.child(add_server_row(weak.clone()))
        }))
        .footer(move |_window, _cx| {
            v_flex()
                .gap_1()
                .child(div().text_sm().text_color(muted).child(
                    "The list above is the effective configuration: the built-in \
                         defaults merged with your config file. Saving writes every \
                         server shown into the file and marks it managed, so the \
                         defaults no longer merge into it — a server removed here \
                         stays removed.",
                ))
        })
}

/// One server's row: a clickable header (chevron + name) that toggles
/// the section, a Remove button, and — while open — the five fields.
/// Collapsing flushes the widgets back into the draft's strings and
/// drops them.
fn server_row(
    index: usize,
    name: &str,
    expanded: bool,
    inputs: Option<&ServerInputs>,
    muted: gpui_kit::Hsla,
    weak: Option<WeakEntity<SettingsScreen>>,
) -> impl IntoElement {
    // The header: a button whose icon is the chevron and whose label is
    // the server's name. Click toggles the section; opening it
    // materializes the widgets, closing it flushes them back into the
    // draft's strings and drops them.
    let toggle = weak.clone();
    let header = h_flex()
        .items_center()
        .gap_2()
        .w_full()
        .child(
            Button::new(format!("toggle-server-{index}"))
                .flex_1()
                .icon(if expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .label(name.to_owned())
                .on_click(move |_, window, cx| {
                    entity::with_weak(toggle.as_ref(), cx, |screen, cx| {
                        if let Some(draft) = screen.servers.get_mut(index) {
                            if draft.expanded {
                                draft.flush_inputs(cx);
                                draft.inputs = None;
                                draft.expanded = false;
                            } else {
                                draft.expanded = true;
                                if draft.inputs.is_none() {
                                    draft.inputs = Some(ServerInputs::materialize(
                                        &draft.name,
                                        &draft.cmd,
                                        &draft.file_extensions,
                                        &draft.root_markers,
                                        &draft.language_ids,
                                        window,
                                        cx,
                                    ));
                                }
                            }
                            cx.notify();
                        }
                    });
                }),
        )
        .child(remove_server_button(index, weak));

    let mut row = v_flex().gap_1().child(header);
    if let Some(inputs) = inputs {
        row = row.child(server_fields(inputs, muted));
    }
    row
}

/// The row's Remove button: drops the draft — its widgets go with it.
fn remove_server_button(index: usize, weak: Option<WeakEntity<SettingsScreen>>) -> Button {
    let weak_remove = weak;
    Button::new(format!("remove-server-{index}"))
        .label("Remove")
        .on_click(move |_, _, cx| {
            entity::with_weak(weak_remove.as_ref(), cx, |screen, cx| {
                if index < screen.servers.len() {
                    screen.servers.remove(index);
                    cx.notify();
                }
            });
        })
}

/// The Add-server row: pushes a blank, already-open draft with its
/// widgets materialized.
fn add_server_row(weak: Option<WeakEntity<SettingsScreen>>) -> impl IntoElement {
    h_flex()
        .justify_end()
        .child(
            Button::new("add-server")
                .label("Add server")
                .on_click(move |_, window, cx| {
                    entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                        let mut draft = ServerDraft::blank();
                        draft.inputs = Some(ServerInputs::materialize(
                            &draft.name,
                            &draft.cmd,
                            &draft.file_extensions,
                            &draft.root_markers,
                            &draft.language_ids,
                            window,
                            cx,
                        ));
                        screen.servers.push(draft);
                        cx.notify();
                    });
                }),
        )
}

/// The five fields of an open server section, each a labeled input whose
/// label spells out the flat format it expects.
fn server_fields(inputs: &ServerInputs, muted: gpui_kit::Hsla) -> impl IntoElement {
    v_flex()
        .gap_2()
        .pt_1()
        .child(server_field("Name", &inputs.name, muted))
        .child(server_field(
            "Command (space-separated)",
            &inputs.cmd,
            muted,
        ))
        .child(server_field(
            "File extensions (comma-separated)",
            &inputs.file_extensions,
            muted,
        ))
        .child(server_field(
            "Root markers (comma-separated)",
            &inputs.root_markers,
            muted,
        ))
        .child(server_field(
            "Language IDs (`ext=lang`, comma-separated)",
            &inputs.language_ids,
            muted,
        ))
}

/// One labeled input of a server section.
fn server_field(
    label: &str,
    input: &Entity<InputState>,
    muted: gpui_kit::Hsla,
) -> impl IntoElement {
    v_flex()
        .gap_1()
        .child(div().text_sm().text_color(muted).child(label.to_owned()))
        .child(Input::new(input).w_full())
}

// ----------------------------------------------------------------------
// The flat spellings, parsed
// ----------------------------------------------------------------------

/// The server editor's flat spellings, parsed into the config layer's
/// serializable form. A draft that cannot be written back — a blank or
/// whitespace-bearing name, an empty command, a malformed language-id
/// pair — comes back as an `Err` with a message fit for a toast.
fn server_draft(draft: &ServerDraft) -> Result<LspServerDraft, String> {
    let name = draft.name.trim();
    if name.is_empty() {
        return Err("a server needs a name".to_owned());
    }
    if name.contains(char::is_whitespace) {
        return Err(format!("the server name `{name}` cannot contain spaces"));
    }
    let cmd = split_cmd(&draft.cmd);
    if cmd.is_empty() {
        return Err(format!("the server `{name}` needs a command"));
    }
    Ok(LspServerDraft {
        name: name.to_owned(),
        cmd,
        file_extensions: split_list(&draft.file_extensions),
        root_markers: split_list(&draft.root_markers),
        language_ids: parse_language_ids(&draft.language_ids)?,
    })
}

/// A command's words: split on any whitespace, dropping the empties.
fn split_cmd(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(std::borrow::ToOwned::to_owned)
        .collect()
}

/// A comma-separated list: trim each item, drop the empties.
fn split_list(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(std::borrow::ToOwned::to_owned)
        .collect()
}

/// `extension=language` pairs: comma-separated, each with a non-empty
/// half on both sides of the `=`. A malformed pair names itself in the
/// error so the user can find it.
fn parse_language_ids(text: &str) -> Result<HashMap<String, String>, String> {
    let mut pairs = HashMap::new();
    for item in text
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        let Some((extension, language_id)) = item.split_once('=') else {
            return Err(format!("the language-id pair `{item}` is missing an `=`"));
        };
        let extension = extension.trim();
        let language_id = language_id.trim();
        if extension.is_empty() || language_id.is_empty() {
            return Err(format!("the language-id pair `{item}` has an empty half"));
        }
        pairs.insert(extension.to_owned(), language_id.to_owned());
    }
    Ok(pairs)
}

/// The UI settings page: theme, the diff viewer's style, line wrapping,
/// the Tests filter, and highlighting — each applied and persisted as it
/// changes. The values live on the root; the fields write through it.
fn ui_page(weak_root: Option<&WeakEntity<RediffApp>>, cx: &Context<SettingsScreen>) -> SettingPage {
    SettingPage::new("UI settings")
        .icon(IconName::Palette)
        .groups(vec![
            SettingGroup::new().title("Appearance").item(
                SettingItem::new("Theme", theme_field(weak_root, cx))
                    .description("Follow the system appearance, or pin a theme."),
            ),
            SettingGroup::new().title("Diff viewer").items(vec![
                SettingItem::new("Diff style", diff_mode_field(weak_root))
                    .description("How the diff viewer lays out a chunk."),
                SettingItem::new("Wrap lines", wrap_field(weak_root))
                    .description("Wrap long diff lines at the pane width."),
                SettingItem::new("Tests in diffs", tests_field(weak_root))
                    .description("Show every hunk, hide the test hunks, or show only them."),
                SettingItem::new("Syntax highlighting", syntax_field(weak_root))
                    .description("Highlight code in the diff viewer."),
            ]),
        ])
}

/// The About page: the app's identity — moved here from the top menu's
/// old About dialog. The tagline rides the page description; the version
/// and the update check stand in their own groups.
fn about_page(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    cx: &Context<SettingsScreen>,
) -> SettingPage {
    let muted = cx.theme().muted_foreground;
    SettingPage::new("About")
        .icon(IconName::Info)
        .description(
            "Code review, chunk by chunk — diffs split into LLM-grouped, readable reviews.",
        )
        .groups(vec![
            SettingGroup::new().item(SettingItem::new(
                "Version",
                SettingField::render(move |_options, _window, _cx| {
                    div()
                        .text_sm()
                        .text_color(muted)
                        // build.rs emits REDIFF_VERSION: the release tag in CI,
                        // the workspace version for plain builds.
                        .child(env!("REDIFF_VERSION"))
                }),
            )),
            updates_group(weak_self, muted),
        ])
}

/// The updates group: the check's state and the controls that drive it
/// — the on-the-spot check, and the install where the app may write
/// itself. A package-managed install gets the notification alone: the
/// row points at the release page, and the package manager stays the
/// one that updates.
fn updates_group(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    muted: gpui_kit::Hsla,
) -> SettingGroup {
    let weak = weak_self.cloned();
    SettingGroup::new()
        .title("Updates")
        .item(SettingItem::render(move |_options, _window, cx| {
            // Snapshot the state once per frame — the element builds
            // from owned data, so the handlers can be 'static.
            let view = entity::read_weak(weak.as_ref(), cx, |screen| screen.update.clone())
                .unwrap_or(UpdateView::Idle);
            match view {
                UpdateView::Idle => v_flex().gap_2().child(status_line(
                    "Updates are checked against GitHub releases at startup, at most once a day.",
                    Some(check_update_button(weak.clone(), "Check for updates")),
                    muted,
                )),
                UpdateView::Checking => {
                    v_flex()
                        .gap_2()
                        .child(status_line("Checking for updates…", None, muted))
                }
                UpdateView::UpToDate => v_flex().gap_2().child(status_line(
                    &format!(
                        "Up to date — rediff {} is the latest.",
                        update::current_version()
                    ),
                    Some(check_update_button(weak.clone(), "Check again")),
                    muted,
                )),
                UpdateView::Available {
                    latest,
                    release_url,
                    target,
                } => match target {
                    // A managed install never self-modifies: the row
                    // names the situation and points at the release.
                    InstallTarget::Managed => v_flex().gap_2().child(status_line(
                        &format!(
                            "{latest} is available — this install is managed by your \
                             package manager; update it with your system's tools."
                        ),
                        Some(view_release_button(release_url)),
                        muted,
                    )),
                    _ => v_flex()
                        .gap_2()
                        .child(status_line(
                            &format!(
                                "{latest} is available — you are on {}.",
                                update::current_version()
                            ),
                            None,
                            muted,
                        ))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(install_update_button(weak.clone(), &latest))
                                .child(check_update_button(weak.clone(), "Check again")),
                        ),
                },
                UpdateView::Installing { latest } => v_flex().gap_2().child(status_line(
                    &format!("Installing rediff {latest}…"),
                    None,
                    muted,
                )),
                UpdateView::Installed { version } => v_flex().gap_2().child(status_line(
                    &format!("rediff {version} is installed — restart rediff to run it."),
                    Some(check_update_button(weak.clone(), "Check again")),
                    muted,
                )),
                UpdateView::Failed(message) => v_flex().gap_2().child(status_line(
                    &message,
                    Some(check_update_button(weak.clone(), "Try again")),
                    muted,
                )),
            }
        }))
}

/// The check button: runs the on-the-spot check through the screen's
/// handle — cache or no cache, the button asks GitHub now.
fn check_update_button(weak: Option<WeakEntity<SettingsScreen>>, label: &'static str) -> Button {
    Button::new("check-for-updates")
        .label(label)
        .on_click(move |_, _, cx| {
            entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                screen.check_for_updates(cx);
            });
        })
}

/// The install button: replaces the app in place through the screen's
/// handle, where the install site is the app's own to write.
fn install_update_button(weak: Option<WeakEntity<SettingsScreen>>, latest: &str) -> Button {
    Button::new("install-update")
        .label(format!("Install {latest}"))
        .on_click(move |_, _, cx| {
            entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                screen.install_update(cx);
            });
        })
}

/// The release-page button: opens the release in the system browser —
/// the managed install's only move, the package manager doing the rest.
fn view_release_button(url: String) -> Button {
    Button::new("view-release-page")
        .ghost()
        .label("View release")
        .on_click(move |_, _, _| {
            github_auth::open_browser(&url);
        })
}

// ----------------------------------------------------------------------
// The fields
// ----------------------------------------------------------------------

/// Dropdown options as owned (value, label) pairs: the settings
/// component wants `SharedString`s.
fn option_pairs<T: Copy>(
    options: &[(T, &str)],
    spelling: fn(T) -> &'static str,
) -> Vec<(SharedString, SharedString)> {
    options
        .iter()
        .map(|(variant, label)| (spelling(*variant).into(), (*label).into()))
        .collect()
}

/// A dropdown over one of the LLM form's fields: the value and set
/// closures travel through the screen's handle. The set notifies — the
/// dropdown's label reads the value at render time.
fn form_dropdown(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    options: Vec<(SharedString, SharedString)>,
    read: fn(&LlmForm) -> SharedString,
    write: fn(&mut LlmForm, String),
) -> SettingField<SharedString> {
    let weak_read = weak_self.cloned();
    let weak_write = weak_self.cloned();
    SettingField::dropdown(
        options,
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |screen| read(&screen.llm_form))
                .unwrap_or_default()
        },
        move |val: SharedString, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |screen, cx| {
                write(&mut screen.llm_form, val.to_string());
                cx.notify();
            });
        },
    )
}

/// An input over one of the LLM form's string fields. The set stays
/// quiet: the input repaints itself, and Save reads the pending value.
fn form_input(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    read: fn(&LlmForm) -> String,
    write: fn(&mut LlmForm, String),
) -> SettingField<SharedString> {
    let weak_read = weak_self.cloned();
    let weak_write = weak_self.cloned();
    SettingField::input(
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |screen| {
                read(&screen.llm_form).into()
            })
            .unwrap_or_default()
        },
        move |val: SharedString, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |screen, _cx| {
                write(&mut screen.llm_form, val.to_string());
            });
        },
    )
}

/// A masked input field: the built-in input cannot mask, so it renders
/// the screen's input entity directly. The API key rides it.
fn masked_field(input: &Entity<InputState>) -> SettingField<SharedString> {
    let entity = input.clone();
    SettingField::render(move |_options, _window, _cx| {
        Input::new(&entity).w(rems(16.)).mask_toggle()
    })
}

/// The Save row: reads the form, writes the config file, lets the root
/// reload it and re-check the gate.
fn save_item(weak_self: Option<&WeakEntity<SettingsScreen>>) -> SettingItem {
    let weak = weak_self.cloned();
    SettingItem::render(move |options, _window, _cx| {
        // The render closure runs on every frame — the click handler
        // takes its own handle per run.
        let weak = weak.clone();
        h_flex().w_full().justify_end().child(
            Button::new("save-llm")
                .label("Save")
                .with_size(options.size())
                .on_click(move |_, _, cx| {
                    entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                        screen.save_llm(cx);
                    });
                }),
        )
    })
}

/// The theme dropdown: the registry's themes headed by "System" — follow
/// the OS appearance (the default); a named theme pins it explicitly.
/// Applied and persisted as it changes. The list is long, so the menu
/// scrolls.
fn theme_field(
    weak_root: Option<&WeakEntity<RediffApp>>,
    cx: &Context<SettingsScreen>,
) -> SettingField<SharedString> {
    let mut options: Vec<(SharedString, SharedString)> = vec![("".into(), "System".into())];
    options.extend(
        ThemeRegistry::global(cx)
            .sorted_themes()
            .iter()
            .map(|theme| {
                let name: SharedString = theme.name.clone();
                (name.clone(), name)
            }),
    );
    let weak_read = weak_root.cloned();
    let weak_write = weak_root.cloned();
    SettingField::scrollable_dropdown(
        options,
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |root| {
                root.ui.theme.as_deref().unwrap_or("").into()
            })
            .unwrap_or_default()
        },
        move |val: SharedString, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |root, cx| {
                let name = (!val.is_empty()).then(|| val.to_string());
                root.set_theme(name.as_deref(), cx);
            });
        },
    )
}

/// The diff style dropdown (Unified | Split | Dynamic): applied and
/// persisted as it changes; open review pages pick the setting up when
/// they render. Dynamic resolves per chunk — split by default, unified
/// when the chunk's files carry only additions or only deletions.
fn diff_mode_field(weak_root: Option<&WeakEntity<RediffApp>>) -> SettingField<SharedString> {
    let options = [
        (DiffModePref::Unified, "Unified"),
        (DiffModePref::Split, "Split"),
        (DiffModePref::Dynamic, "Dynamic"),
    ];
    let weak_read = weak_root.cloned();
    let weak_write = weak_root.cloned();
    SettingField::dropdown(
        option_pairs(&options, DiffModePref::as_str),
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |root| {
                root.ui.diff_mode.as_str().into()
            })
            .unwrap_or_default()
        },
        move |val: SharedString, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |root, cx| {
                root.set_diff_mode(DiffModePref::from_spelling(&val), cx);
            });
        },
    )
}

/// The wrap-lines switch: long diff lines wrap at the pane width instead
/// of scrolling horizontally. Applied and persisted as it flips; open
/// review pages pick the setting up when they render.
fn wrap_field(weak_root: Option<&WeakEntity<RediffApp>>) -> SettingField<bool> {
    let weak_read = weak_root.cloned();
    let weak_write = weak_root.cloned();
    SettingField::switch(
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |root| root.ui.wrap).unwrap_or_default()
        },
        move |val: bool, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |root, cx| {
                root.set_wrap(val, cx);
            });
        },
    )
}

/// The Tests-in-diffs dropdown: which hunks the review stack shows, by
/// test content — Show (every hunk), Hide (test hunks out; a chunk left
/// with only test hunks drops out), Only tests (test hunks in; a chunk
/// without them drops out). Applied and persisted as it changes; the
/// value is the same one the review sidebar's View section writes.
fn tests_field(weak_root: Option<&WeakEntity<RediffApp>>) -> SettingField<SharedString> {
    // The labels here are the settings page's own; the review sidebar's
    // dropdown spells the same values With / Without / Only.
    let options = [
        (TestsFilter::With, "Show"),
        (TestsFilter::Without, "Hide"),
        (TestsFilter::Only, "Only tests"),
    ];
    let weak_read = weak_root.cloned();
    let weak_write = weak_root.cloned();
    SettingField::dropdown(
        option_pairs(&options, TestsFilter::as_str),
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |root| {
                root.ui.tests_filter.as_str().into()
            })
            .unwrap_or_default()
        },
        move |val: SharedString, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |root, cx| {
                root.set_tests_filter(TestsFilter::from_spelling(&val), cx);
            });
        },
    )
}

/// The syntax-highlighting switch: applied and persisted as it flips.
fn syntax_field(weak_root: Option<&WeakEntity<RediffApp>>) -> SettingField<bool> {
    let weak_read = weak_root.cloned();
    let weak_write = weak_root.cloned();
    SettingField::switch(
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |root| root.ui.syntax_highlight)
                .unwrap_or_default()
        },
        move |val: bool, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |root, cx| {
                root.set_syntax_highlight(val, cx);
            });
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_type_spelling_matches_serde() {
        for (api_type, _) in API_TYPE_OPTIONS {
            let spelled = api_type_str(api_type);
            assert_eq!(
                serde_json::to_string(&api_type).expect("serializes"),
                format!("\"{spelled}\""),
            );
            assert_eq!(api_type_from(spelled), api_type);
        }
    }

    #[test]
    fn reasoning_spelling_matches_serde() {
        for (reasoning, _) in REASONING_OPTIONS {
            let spelled = reasoning_str(reasoning);
            assert_eq!(
                serde_json::to_string(&reasoning).expect("serializes"),
                format!("\"{spelled}\""),
            );
            assert_eq!(reasoning_from(spelled), reasoning);
        }
    }

    #[test]
    fn context_mode_spelling_matches_serde() {
        for (context_mode, _) in CONTEXT_MODE_OPTIONS {
            let spelled = context_mode_str(context_mode);
            assert_eq!(
                serde_json::to_string(&context_mode).expect("serializes"),
                format!("\"{spelled}\""),
            );
            assert_eq!(context_mode_from(spelled), context_mode);
        }
    }

    /// A draft with every field filled, for the parse tests.
    fn full_draft() -> ServerDraft {
        ServerDraft {
            name: "my-server".to_owned(),
            cmd: "my-server --stdio".to_owned(),
            file_extensions: "rs, rust".to_owned(),
            root_markers: "Cargo.toml".to_owned(),
            language_ids: "rs=rust, ry=rat".to_owned(),
            expanded: false,
            inputs: None,
        }
    }

    #[test]
    fn a_full_draft_parses_into_the_serializable_form() {
        let draft = full_draft();
        let parsed = server_draft(&draft).expect("parses");
        assert_eq!(parsed.name, "my-server");
        assert_eq!(parsed.cmd, ["my-server", "--stdio"]);
        assert_eq!(parsed.file_extensions, ["rs", "rust"]);
        assert_eq!(parsed.root_markers, ["Cargo.toml"]);
        assert_eq!(parsed.language_ids.get("rs"), Some(&"rust".to_owned()));
        assert_eq!(parsed.language_ids.get("ry"), Some(&"rat".to_owned()));
    }

    #[test]
    fn a_blank_or_whitespace_carrying_name_is_rejected() {
        let mut draft = full_draft();
        draft.name = "   ".to_owned();
        assert!(server_draft(&draft).is_err(), "blank name");
        draft.name = "my server".to_owned();
        assert!(server_draft(&draft).is_err(), "space in name");
    }

    #[test]
    fn an_empty_command_is_rejected() {
        let mut draft = full_draft();
        draft.cmd = "   ".to_owned();
        let err = server_draft(&draft).expect_err("empty command");
        assert!(
            err.contains("my-server"),
            "the error names the server: {err}"
        );
    }

    #[test]
    fn the_flat_spellings_split_as_documented() {
        assert_eq!(split_cmd("  a   b\tc "), ["a", "b", "c"]);
        assert_eq!(split_list(" rs , rust ,, "), ["rs", "rust"]);
        assert_eq!(split_list(""), Vec::<String>::new());
    }

    #[test]
    fn language_id_pairs_parse_and_malformed_ones_name_themselves() {
        let pairs = parse_language_ids(" rs = rust ").expect("parses");
        assert_eq!(pairs.get("rs"), Some(&"rust".to_owned()));

        let err = parse_language_ids("rs").expect_err("missing =");
        assert!(err.contains("rs"), "the error names the pair: {err}");
        let err = parse_language_ids("rs=").expect_err("empty half");
        assert!(err.contains("rs="), "the error names the pair: {err}");
    }

    /// The screen seeds the server editor from the effective config:
    /// every server of the merged map, sorted by name (the map's
    /// iteration order is random), its fields spelled flat the way the
    /// inputs and the parser expect.
    #[gpui_kit::test]
    fn the_server_editor_seeds_from_the_effective_config(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let config = screen_test_config();
        let (screen, cx) =
            cx.add_window_view(|window, cx| SettingsScreen::new(&config, None, window, cx));

        let seeded = cx.update(|_window, cx| {
            screen
                .read(cx)
                .servers
                .iter()
                .map(|draft| {
                    (
                        draft.name.clone(),
                        draft.cmd.clone(),
                        draft.file_extensions.clone(),
                        draft.language_ids.clone(),
                    )
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(
            seeded,
            [
                (
                    "alpha".to_owned(),
                    "alpha --stdio".to_owned(),
                    "rs, rust".to_owned(),
                    "rs=rust".to_owned()
                ),
                (
                    "beta".to_owned(),
                    "beta".to_owned(),
                    "bt".to_owned(),
                    String::new()
                ),
            ]
        );
    }

    /// The whole screen draws: every page's tree builds each frame —
    /// the page builders all run, so a panic in any of them (a field
    /// helper, the servers group, the warmup knobs) surfaces here.
    #[gpui_kit::test]
    fn the_settings_screen_draws(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let config = screen_test_config();
        let (_screen, cx) =
            cx.add_window_view(|window, cx| SettingsScreen::new(&config, None, window, cx));
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
    }

    /// The GitHub page draws in every sign-in state — including the
    /// codes' waiting shape, whose copy controls own their text: a
    /// panic in any state branch surfaces here.
    #[gpui_kit::test]
    fn the_github_page_draws_in_every_sign_in_state(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let config = screen_test_config();
        let (screen, cx) =
            cx.add_window_view(|window, cx| SettingsScreen::new(&config, None, window, cx));
        // The page reads the state through the screen's own handle —
        // without it every render falls back to signed-out.
        let weak_self = screen.downgrade();
        screen.update(cx, |screen, _| screen.set_weak_self(weak_self));

        let states = [
            GithubAuthView::SignedOut,
            GithubAuthView::Starting,
            GithubAuthView::Waiting {
                user_code: "WDJB-MJHT".to_owned(),
                verification_uri: "https://github.com/login/device".to_owned(),
            },
            GithubAuthView::SignedIn {
                login: Some("octocat".to_owned()),
            },
        ];
        for state in states {
            cx.update(|_window, cx| {
                screen.update(cx, |screen, cx| {
                    screen.github_auth = state.clone();
                    cx.notify();
                });
            });
            for _ in 0..2 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    _ = window.draw(cx);
                });
            }
        }
    }

    /// The updates row draws in every state — including the available
    /// shape, whose install and check controls own their labels, and
    /// the managed install, which carries the release-page button
    /// instead: a panic in any state branch surfaces here.
    #[gpui_kit::test]
    fn the_updates_row_draws_in_every_state(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let config = screen_test_config();
        let (screen, cx) =
            cx.add_window_view(|window, cx| SettingsScreen::new(&config, None, window, cx));
        // The row reads the state through the screen's own handle —
        // without it every render falls back to idle.
        let weak_self = screen.downgrade();
        screen.update(cx, |screen, _| screen.set_weak_self(weak_self));

        let states = [
            UpdateView::Idle,
            UpdateView::Checking,
            UpdateView::UpToDate,
            UpdateView::Available {
                latest: "0.2.0".to_owned(),
                release_url: "https://github.com/s3rius/rediff/releases/tag/0.2.0".to_owned(),
                target: InstallTarget::Binary(std::path::PathBuf::from(
                    "/home/u/.local/bin/rediff-desktop",
                )),
            },
            UpdateView::Available {
                latest: "0.2.0".to_owned(),
                release_url: "https://github.com/s3rius/rediff/releases/tag/0.2.0".to_owned(),
                target: InstallTarget::Managed,
            },
            UpdateView::Installing {
                latest: "0.2.0".to_owned(),
            },
            UpdateView::Installed {
                version: "0.2.0".to_owned(),
            },
            UpdateView::Failed("the GitHub API returned 403".to_owned()),
        ];
        for state in states {
            cx.update(|_window, cx| {
                screen.update(cx, |screen, cx| {
                    screen.update = state.clone();
                    cx.notify();
                });
            });
            for _ in 0..2 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    _ = window.draw(cx);
                });
            }
        }
    }

    /// The widgets materialize seeded with the draft's strings, and
    /// [`ServerDraft::flush_inputs`] reads them back — the round trip
    /// the editor's collapse and Save both rely on.
    #[gpui_kit::test]
    fn a_draft_materializes_its_widgets_and_flushes_them_back(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        // The window view carries the window the widgets need; the
        // screen itself stays idle here.
        let config = screen_test_config();
        let (_screen, cx) =
            cx.add_window_view(|window, cx| SettingsScreen::new(&config, None, window, cx));
        let mut draft = ServerDraft {
            name: "alpha".to_owned(),
            cmd: "alpha --stdio".to_owned(),
            file_extensions: "rs, rust".to_owned(),
            root_markers: "Cargo.toml".to_owned(),
            language_ids: "rs=rust".to_owned(),
            expanded: false,
            inputs: None,
        };
        cx.update(|window, cx| {
            draft.inputs = Some(ServerInputs::materialize(
                &draft.name,
                &draft.cmd,
                &draft.file_extensions,
                &draft.root_markers,
                &draft.language_ids,
                window,
                cx,
            ));
            let inputs = draft.inputs.as_ref().expect("materialized");
            assert_eq!(inputs.name.read(cx).value(), "alpha");
            assert_eq!(inputs.cmd.read(cx).value(), "alpha --stdio");
            assert_eq!(inputs.file_extensions.read(cx).value(), "rs, rust");
            assert_eq!(inputs.root_markers.read(cx).value(), "Cargo.toml");
            assert_eq!(inputs.language_ids.read(cx).value(), "rs=rust");

            // Typing moves the widget, not the string: the flush is what
            // carries the edit back into the draft.
            inputs.cmd.update(cx, |input, cx| {
                input.set_value("gopls".to_owned(), window, cx);
            });
            assert_eq!(draft.cmd, "alpha --stdio", "the string lags the widget");
            draft.flush_inputs(cx);
        });
        assert_eq!(draft.cmd, "gopls", "the flush carried the edit back");
    }

    /// A small config for the screen tests: an LLM section and two
    /// servers — `beta` listed first in the document, to prove the
    /// editor sorts the rows by name.
    fn screen_test_config() -> RediffConfig {
        toml::from_str(
            r#"
            [llm]
            api_type = "openai"
            base_url = "https://api.example.test/v1"
            reasoning = "medium"
            api_key = "sk-test"
            model = "some-model"

            [lsp.beta]
            cmd = ["beta"]
            file_extensions = ["bt"]
            root_markers = []
            language_ids = {}

            [lsp.alpha]
            cmd = ["alpha", "--stdio"]
            file_extensions = ["rs", "rust"]
            root_markers = ["Cargo.toml"]
            language_ids = { rs = "rust" }
            "#,
        )
        .expect("the config parses")
    }
}
