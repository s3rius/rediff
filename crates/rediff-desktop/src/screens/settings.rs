//! The Settings screen's entity (§6.6): it owns everything the settings
//! page touches — the LLM form's pending values, the persisted UI
//! settings — and performs the saves. Only genuinely cross-screen effects
//! travel to the root: the global theme swap, the config reload + gate
//! re-check, and the toasts.

use gpui_kit::{
    AppContext as _, Context, Entity, WeakEntity, Window,
    base::{NavMotion, NavStackState},
    component::input::InputState,
};
use secrecy::ExposeSecret as _;

use crate::{
    app::RediffApp,
    config, entity,
    settings::{DiffModePref, TestsFilter, UiSettings},
};

/// The LLM form's pending values (§6.6): what the fields hold until
/// Save writes them to the config file. The screen outlives its place on
/// the stack, so unsaved edits survive navigation.
pub struct LlmForm {
    /// The provider as the config wants it (`openai`/`anthropic`).
    pub api_type: String,
    /// The reasoning level (`low`…`xhigh`).
    pub reasoning: String,
    pub base_url: String,
    pub model: String,
}

impl LlmForm {
    fn from_config(config: &rediff_core::RediffConfig) -> Self {
        Self {
            api_type: match config.llm.api_type {
                rediff_core::ApiType::OpenAi => "openai",
                rediff_core::ApiType::Anthropic => "anthropic",
            }
            .to_owned(),
            reasoning: reasoning_str(config).to_owned(),
            base_url: config.llm.base_url.clone(),
            model: config.llm.model.clone(),
        }
    }
}

/// The reasoning level as its TOML spelling (`low`…`xhigh`) — the enum's
/// serde rename is exactly what the file uses.
const fn reasoning_str(config: &rediff_core::RediffConfig) -> &'static str {
    match config.llm.reasoning {
        rediff_core::Reasoning::Low => "low",
        rediff_core::Reasoning::Medium => "medium",
        rediff_core::Reasoning::High => "high",
        rediff_core::Reasoning::XHigh => "xhigh",
    }
}

pub struct SettingsScreen {
    /// Set by the root right after construction; the config save and the
    /// back button travel through it.
    pub(crate) weak: Option<WeakEntity<RediffApp>>,
    /// The screen's own handle, set right after construction — the view's
    /// field closures reach the screen's state through it.
    pub(crate) weak_self: Option<WeakEntity<Self>>,
    /// The navigation stack, shared with the root — the back button pops
    /// it directly.
    stack: Entity<NavStackState>,
    /// The LLM form's pending values: Save persists them (§6.6).
    pub(crate) llm_form: LlmForm,
    /// The API-key input — its own entity because the settings component's
    /// built-in input field cannot mask; Save reads it (§6.6).
    pub(crate) api_key: Entity<InputState>,
    /// The persisted UI settings (§6.6): theme, diff mode, highlighting.
    /// Owned here because Settings is the only surface that edits them.
    pub(crate) ui: UiSettings,
}

impl SettingsScreen {
    pub fn new(
        config: &rediff_core::RediffConfig,
        weak: Option<WeakEntity<RediffApp>>,
        stack: Entity<NavStackState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let ui = UiSettings::load();
        let llm_form = LlmForm::from_config(config);
        let api_key = cx.new(|cx| {
            let mut input = InputState::new(window, cx).masked(true);
            input.set_value(config.llm.api_key.expose_secret().to_owned(), window, cx);
            input
        });
        Self {
            weak,
            weak_self: None,
            stack,
            llm_form,
            api_key,
            ui,
        }
    }

    /// The header's back button: pop to the page Settings was opened
    /// from. While the gate is blocking, the button is not rendered at
    /// all, so there is nothing to guard.
    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        let stack = self.stack.clone();
        stack.update(cx, |stack, cx| {
            stack.pop(NavMotion::Immediate, cx);
        });
        cx.notify();
    }

    /// The root's handle, propagated when the root sets its own.
    pub fn set_weak(&mut self, weak: WeakEntity<RediffApp>) {
        self.weak = Some(weak);
    }

    /// The screen's own handle, set right after construction.
    pub fn set_weak_self(&mut self, weak: WeakEntity<Self>) {
        self.weak_self = Some(weak);
    }

    /// Save the LLM form (§6.6): validate (mirroring the gate, §5.6),
    /// write the `[llm]` section, then let the root reload the config and
    /// re-check the gate.
    pub fn save_llm(&self, cx: &mut Context<Self>) {
        let base_url = self.llm_form.base_url.clone();
        let model = self.llm_form.model.clone();
        let api_key = self.api_key.read(cx).value().to_string();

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
            crate::app::toast(
                self.weak.as_ref(),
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
                &self.llm_form.api_type,
                &base_url,
                &self.llm_form.reasoning,
                &api_key,
                &model,
            ) {
                root.notify(format!("cannot save the config: {err}"));
                return;
            }
            root.config_saved(cx);
        });
        cx.notify();
    }

    /// Theme (§6.6): persist here, swap the global theme through the root's
    /// theme policy.
    pub fn set_theme(&mut self, name: Option<&str>, cx: &mut Context<Self>) {
        self.ui.theme = name.map(str::to_owned);
        self.ui.save();
        entity::with_weak(self.weak.as_ref(), cx, |app, cx| {
            app.apply_theme_pref(name, cx);
        });
        cx.notify();
    }

    /// Diff view mode (§6.6): persist here; open review pages pick the
    /// setting up when they render. Also written from the review page's
    /// Options menu — the value is global, every diff view reads it.
    pub fn set_diff_mode(&mut self, mode: DiffModePref, cx: &mut Context<Self>) {
        self.ui.diff_mode = mode;
        self.ui.save();
        cx.notify();
    }

    /// Syntax highlighting (§6.6): persist here; the review view reads the
    /// setting when it renders.
    pub fn set_syntax_highlight(&mut self, on: bool, cx: &mut Context<Self>) {
        self.ui.syntax_highlight = on;
        self.ui.save();
        cx.notify();
    }

    /// The Options menu's Tests filter: persist here; live review pages
    /// apply it on the menu click, future ones read it when they render.
    pub fn set_tests_filter(&mut self, filter: TestsFilter, cx: &mut Context<Self>) {
        self.ui.tests_filter = filter;
        self.ui.save();
        cx.notify();
    }

    /// Line wrapping (the Options menu's `wrap` flag): persist here; the
    /// review view reads it when it renders.
    pub fn set_wrap(&mut self, on: bool, cx: &mut Context<Self>) {
        self.ui.wrap = on;
        self.ui.save();
        cx.notify();
    }
}

impl gpui_kit::Render for SettingsScreen {
    fn render(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        crate::views::settings_view::render(self, cx)
    }
}
