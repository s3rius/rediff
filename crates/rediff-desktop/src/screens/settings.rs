//! The Settings screen's entity (§6.6): it owns everything the two tabs
//! touch — the tab itself, the form entities, the persisted UI settings —
//! and performs the saves. Only genuinely cross-screen effects travel to
//! the root: the global theme swap, the config reload + gate re-check,
//! and the toasts.

use gpui_kit::{
    Context, Entity, Subscription, WeakEntity, Window,
    base::{NavMotion, NavStackState},
    component::select::SelectEvent,
};

use crate::{
    app::RediffApp,
    config, entity,
    settings::{DiffModePref, TestsFilter, UiSettings},
    views::settings_view::{OptionDelegate, SettingsForm},
};

/// Which settings tab is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    Llm,
    Ui,
}

pub struct SettingsScreen {
    /// Set by the root right after construction; the config save and the
    /// back button travel through it.
    pub(crate) weak: Option<WeakEntity<RediffApp>>,
    /// The screen's own handle, set right after construction — the view's
    /// click handlers reach the screen's methods through it.
    pub(crate) weak_self: Option<WeakEntity<Self>>,
    /// The navigation stack, shared with the root — the back button pops
    /// it directly.
    stack: Entity<NavStackState>,
    pub tab: SettingsTab,
    pub form: SettingsForm,
    /// The persisted UI settings (§6.6): theme, diff mode, highlighting.
    /// Owned here because Settings is the only surface that edits them.
    pub(crate) ui: UiSettings,
    /// Kept alive for the screen's lifetime — dropping a subscription
    /// detaches the event wiring. Never touched again, hence the
    /// underscore: it exists purely to be dropped with `Self`.
    _subs: Vec<Subscription>,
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
        let form = SettingsForm::build(config, &ui, window, cx);
        let subs = vec![
            // Provider & reasoning: remembered on the form, read on save.
            cx.subscribe(
                &form.api_type_select,
                |screen, _e, ev: &SelectEvent<OptionDelegate>, _cx| {
                    if let SelectEvent::Confirm(Some(value)) = ev {
                        screen.form.api_type.clone_from(value);
                    }
                },
            ),
            cx.subscribe(
                &form.reasoning_select,
                |screen, _e, ev: &SelectEvent<OptionDelegate>, _cx| {
                    if let SelectEvent::Confirm(Some(value)) = ev {
                        screen.form.reasoning.clone_from(value);
                    }
                },
            ),
            // Theme & diff mode: applied and persisted immediately.
            cx.subscribe(
                &form.theme_select,
                |screen, _e, ev: &SelectEvent<OptionDelegate>, cx| {
                    if let SelectEvent::Confirm(Some(value)) = ev {
                        let name = (!value.is_empty()).then_some(value.as_str());
                        screen.set_theme(name, cx);
                    }
                },
            ),
            cx.subscribe(
                &form.diff_mode_select,
                |screen, _e, ev: &SelectEvent<OptionDelegate>, cx| {
                    if let SelectEvent::Confirm(Some(value)) = ev {
                        let mode = match value.as_str() {
                            "split" => DiffModePref::Split,
                            _ => DiffModePref::Unified,
                        };
                        screen.set_diff_mode(mode, cx);
                    }
                },
            ),
        ];
        Self {
            weak,
            weak_self: None,
            stack,
            tab: SettingsTab::Llm,
            form,
            ui,
            _subs: subs,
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

    pub fn set_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        self.tab = tab;
        cx.notify();
    }

    /// Save the LLM form (§6.6): validate (mirroring the gate, §5.6),
    /// write the `[llm]` section, then let the root reload the config and
    /// re-check the gate.
    pub fn save_llm(&self, cx: &mut Context<Self>) {
        let base_url = self.form.base_url.read(cx).value().to_string();
        let model = self.form.model.read(cx).value().to_string();
        let api_key = self.form.api_key.read(cx).value().to_string();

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
                &self.form.api_type,
                &base_url,
                &self.form.reasoning,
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
        entity::with_weak(self.weak.as_ref(), cx, |app, cx| app.apply_theme_pref(name, cx));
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