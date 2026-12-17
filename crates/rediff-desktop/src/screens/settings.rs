//! The Settings screen's entity (§6.6): the form entities, the tab, and
//! the form subscriptions. Saving the LLM config and the UI toggles are
//! root concerns — they write the shared config file or apply app-wide —
//! so the screen routes them through the root's handle.

use gpui_kit::{Context, Subscription, WeakEntity, Window, component::select::SelectEvent};

use crate::{
    app::RediffApp,
    settings::{DiffModePref, UiSettings},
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
    /// Set by the root right after construction; theme pinning, diff mode
    /// and the config save travel through it.
    weak: Option<WeakEntity<RediffApp>>,
    pub tab: SettingsTab,
    pub form: SettingsForm,
    /// Kept alive for the screen's lifetime — dropping a subscription
    /// detaches the event wiring. Never touched again, hence the
    /// underscore: it exists purely to be dropped with `Self`.
    _subs: Vec<Subscription>,
}

impl SettingsScreen {
    pub fn new(
        config: &rediff_core::RediffConfig,
        ui: &UiSettings,
        weak: Option<WeakEntity<RediffApp>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let form = SettingsForm::build(config, ui, window, cx);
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
            // Theme & diff mode: applied and persisted immediately — root
            // concerns, routed through the handle.
            cx.subscribe(
                &form.theme_select,
                |screen, _e, ev: &SelectEvent<OptionDelegate>, cx| {
                    if let SelectEvent::Confirm(Some(value)) = ev {
                        let name = if value.is_empty() {
                            None
                        } else {
                            Some(value.clone())
                        };
                        if let Some(root) = screen.weak.as_ref().and_then(WeakEntity::upgrade) {
                            root.update(cx, |app, cx| app.set_theme(name, cx));
                        }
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
                        if let Some(root) = screen.weak.as_ref().and_then(WeakEntity::upgrade) {
                            root.update(cx, |app, cx| app.set_diff_mode(mode, cx));
                        }
                    }
                },
            ),
        ];
        Self {
            weak,
            tab: SettingsTab::Llm,
            form,
            _subs: subs,
        }
    }

    /// The root's handle, propagated when the root sets its own.
    pub fn set_weak(&mut self, weak: WeakEntity<RediffApp>) {
        self.weak = Some(weak);
    }

    pub fn set_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        self.tab = tab;
        cx.notify();
    }
}