//! The Settings view (§6.6): two tabs — LLM configuration (edits the
//! CLI-compatible config file) and UI settings (theme, diff viewer).

use gpui_kit::{
    Context, Entity, FontWeight, Window, div, prelude::*, rems,
    component::{
        ActiveTheme as _, Sizable as _, button::Button, button::ButtonVariants as _,
        h_flex,
        input::{Input, InputState},
        select::{Select, SelectState},
        searchable_list::{SearchableListDelegate, SearchableListItem},
        scroll::ScrollableElement as _,
        switch::Switch,
        tab::{Tab, TabBar},
        theme::ThemeRegistry,
        v_flex,
    },
};
use secrecy::ExposeSecret as _;

use crate::{
    app::{RediffApp, SettingsTab},
    settings::DiffModePref,
};

/// The settings form's entities — created once, at app startup.
pub struct SettingsForm {
    /// The selected provider, as the config wants it (`openai`/`anthropic`).
    pub api_type: String,
    /// The selected reasoning level (`low`…`xhigh`).
    pub reasoning: String,
    pub api_type_select: Entity<SelectState<OptionDelegate>>,
    pub base_url: Entity<InputState>,
    pub model: Entity<InputState>,
    pub api_key: Entity<InputState>,
    pub reasoning_select: Entity<SelectState<OptionDelegate>>,
    pub theme_select: Entity<SelectState<OptionDelegate>>,
    pub diff_mode_select: Entity<SelectState<OptionDelegate>>,
}

impl SettingsForm {
    /// Build every form entity from the current config + UI settings.
    pub fn build(app: &RediffApp, window: &mut Window, cx: &mut Context<RediffApp>) -> Self {
        let api_items = vec![
            OptionItem::new("OpenAI", "openai"),
            OptionItem::new("Anthropic", "anthropic"),
        ];
        let api_type = match app.config.llm.api_type {
            rediff_core::ApiType::OpenAi => "openai",
            rediff_core::ApiType::Anthropic => "anthropic",
        };
        let api_pos = position_of(&api_items, api_type);

        let reasoning_items = vec![
            OptionItem::new("Low", "low"),
            OptionItem::new("Medium", "medium"),
            OptionItem::new("High", "high"),
            OptionItem::new("XHigh", "xhigh"),
        ];
        let reasoning = reasoning_str(&app.config);
        let reasoning_pos = position_of(&reasoning_items, &reasoning);

        let base_url = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(app.config.llm.base_url.clone(), window, cx);
            input
        });
        let model = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(app.config.llm.model.clone(), window, cx);
            input
        });
        let api_key = cx.new(|cx| {
            let mut input = InputState::new(window, cx).masked(true);
            input.set_value(
                app.config.llm.api_key.expose_secret().to_owned(),
                window,
                cx,
            );
            input
        });

        let theme_items = theme_items(cx);
        // Row 0 is "System" — the follow-the-OS entry, shown whenever no
        // explicit theme is pinned.
        let system_row = gpui_kit::component::IndexPath::new(0);
        let theme_pos = Some(
            app.ui
                .theme
                .as_deref()
                .and_then(|name| position_of(&theme_items, name))
                .unwrap_or(system_row),
        );

        let diff_mode_items = vec![
            OptionItem::new("Unified", "unified"),
            OptionItem::new("Split", "split"),
        ];
        let diff_mode = match app.ui.diff_mode {
            DiffModePref::Unified => "unified",
            DiffModePref::Split => "split",
        };
        let diff_mode_pos = position_of(&diff_mode_items, diff_mode);

        Self {
            api_type: api_type.to_owned(),
            reasoning,
            api_type_select: cx.new(|cx| {
                SelectState::new(
                    OptionDelegate { items: api_items },
                    api_pos,
                    window,
                    cx,
                )
            }),
            base_url,
            model,
            api_key,
            reasoning_select: cx.new(|cx| {
                SelectState::new(
                    OptionDelegate {
                        items: reasoning_items,
                    },
                    reasoning_pos,
                    window,
                    cx,
                )
            }),
            theme_select: cx.new(|cx| {
                SelectState::new(
                    OptionDelegate {
                        items: theme_items,
                    },
                    theme_pos,
                    window,
                    cx,
                )
            }),
            diff_mode_select: cx.new(|cx| {
                SelectState::new(
                    OptionDelegate {
                        items: diff_mode_items,
                    },
                    diff_mode_pos,
                    window,
                    cx,
                )
            }),
        }
    }
}

/// The registry's themes, headed by "System" — follow the OS appearance
/// (the default); the named themes pin light or dark explicitly.
fn theme_items(cx: &gpui_kit::App) -> Vec<OptionItem> {
    let mut items = vec![OptionItem::new("System", "")];
    items.extend(
        ThemeRegistry::global(cx)
            .sorted_themes()
            .iter()
            .map(|theme| OptionItem::new(&theme.name, &theme.name)),
    );
    items
}

fn position_of(items: &[OptionItem], value: &str) -> Option<gpui_kit::component::IndexPath> {
    items
        .iter()
        .position(|item| item.value == value)
        .map(gpui_kit::component::IndexPath::new)
}

/// The reasoning level as its TOML spelling (`low`…`xhigh`). `Reasoning`
/// is not re-exported at the core root, so read it through the config's
/// own serialization — serde's lowercase rename is exactly what the file
/// uses.
fn reasoning_str(config: &rediff_core::RediffConfig) -> String {
    let raw = toml::to_string(&config.llm).expect("the LLM config serializes");
    let parsed: toml::Table = raw.parse().expect("the serialized LLM config parses");
    parsed
        .get("reasoning")
        .and_then(|value| value.as_str())
        .unwrap_or("medium")
        .to_owned()
}

// ----------------------------------------------------------------------
// The option dropdown delegate (provider, reasoning, theme, diff mode)
// ----------------------------------------------------------------------

#[derive(Clone)]
pub struct OptionItem {
    pub label: String,
    pub value: String,
}

impl OptionItem {
    fn new(label: &str, value: &str) -> Self {
        Self {
            label: label.to_owned(),
            value: value.to_owned(),
        }
    }
}

impl SearchableListItem for OptionItem {
    type Value = String;

    fn title(&self) -> gpui_kit::SharedString {
        self.label.as_str().into()
    }

    fn value(&self) -> &String {
        &self.value
    }
}

pub struct OptionDelegate {
    pub items: Vec<OptionItem>,
}

impl SearchableListDelegate for OptionDelegate {
    type Item = OptionItem;

    fn items_count(&self, _section: usize) -> usize {
        self.items.len()
    }

    fn item(&self, ix: gpui_kit::component::IndexPath) -> Option<&Self::Item> {
        self.items.get(ix.row)
    }

    fn position<V>(&self, value: &V) -> Option<gpui_kit::component::IndexPath>
    where
        Self::Item: SearchableListItem<Value = V>,
        V: PartialEq,
    {
        self.items
            .iter()
            .position(|item| *item.value() == *value)
            .map(gpui_kit::component::IndexPath::new)
    }
}

// ----------------------------------------------------------------------
// Rendering
// ----------------------------------------------------------------------

pub fn render(app: &RediffApp, cx: &Context<RediffApp>) -> impl IntoElement {
    let weak = app.weak.clone();
    let weak_back = weak.clone();
    let tab = app.settings_tab;
    let gate = app.gate_blocking;

    v_flex()
        .size_full()
        .p_4()
        .gap_4()
        .child(
            h_flex()
                .flex_none()
                .gap_2()
                .items_center()
                .when(!gate, |this| {
                    this.child(
                        Button::new("settings-back")
                            .ghost()
                            .small()
                            .label("Back")
                            .on_click(move |_, _, cx| {
                                if let Some(app) =
                                    weak_back.as_ref().and_then(gpui_kit::WeakEntity::upgrade)
                                {
                                    app.update(cx, super::super::app::RediffApp::settings_back);
                                }
                            }),
                    )
                })
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::MEDIUM)
                        .child("Settings"),
                ),
        )
        .child(
            TabBar::new("settings-tabs")
                .selected_index(usize::from(tab == SettingsTab::Ui))
                .on_click(move |ix, _, cx| {
                    if let Some(app) = weak.as_ref().and_then(gpui_kit::WeakEntity::upgrade) {
                        let tab = if *ix == 0 {
                            SettingsTab::Llm
                        } else {
                            SettingsTab::Ui
                        };
                        app.update(cx, |app, cx| app.set_settings_tab(tab, cx));
                    }
                })
                .child(Tab::new().label("LLM configuration"))
                .child(Tab::new().label("UI settings")),
        )
        .when(tab == SettingsTab::Llm, |this| {
            this.child(llm_tab(app, cx))
        })
        .when(tab == SettingsTab::Ui, |this| this.child(ui_tab(app)))
}

/// The LLM tab (§6.6): provider, base URL, model, masked API key,
/// reasoning — plus the config file path and the gate status.
fn llm_tab(app: &RediffApp, cx: &Context<RediffApp>) -> gpui_kit::AnyElement {
    let Some(form) = app.settings_form.as_ref() else {
        return div().into_any_element();
    };
    let weak = app.weak.clone();
    let base_url = form.base_url.clone();
    let model = form.model.clone();
    let api_key = form.api_key.clone();
    let api_type_select = form.api_type_select.clone();
    let reasoning_select = form.reasoning_select.clone();
    let muted = cx.theme().muted_foreground;

    let gate_status = if app.gate_missing.is_empty() {
        "The LLM is configured — the gate is open.".to_owned()
    } else {
        format!(
            "Not configured yet (missing: {}) — the app stays here until it validates.",
            app.gate_missing.join(", ")
        )
    };

    v_flex()
        .flex_1()
        .min_h_0()
        .gap_3()
        .overflow_y_scrollbar()
        .child(
            v_flex()
                .gap_1()
                .child(div().text_sm().text_color(muted).child("Config file"))
                .child(
                    div()
                        .text_sm()
                        .child(app.config_path.to_string_lossy().to_string()),
                )
                .child(div().text_sm().text_color(muted).child(gate_status)),
        )
        .child(
            v_flex()
                .gap_1()
                .child(div().text_sm().child("Provider"))
                .child(div().w(rems(16.)).child(Select::new(&api_type_select))),
        )
        .child(
            v_flex()
                .gap_1()
                .child(div().text_sm().child("Base URL"))
                .child(div().w(rems(24.)).child(Input::new(&base_url))),
        )
        .child(
            v_flex()
                .gap_1()
                .child(div().text_sm().child("Model"))
                .child(div().w(rems(24.)).child(Input::new(&model))),
        )
        .child(
            v_flex()
                .gap_1()
                .child(div().text_sm().child("API key"))
                .child(
                    div()
                        .w(rems(24.))
                        .child(Input::new(&api_key).mask_toggle()),
                ),
        )
        .child(
            v_flex()
                .gap_1()
                .child(div().text_sm().child("Reasoning level"))
                .child(div().w(rems(16.)).child(Select::new(&reasoning_select))),
        )
        .child(
            Button::new("save-llm")
                .label("Save")
                .on_click(move |_, _, cx| {
                    let Some(app) = weak.as_ref().and_then(gpui_kit::WeakEntity::upgrade) else {
                        return;
                    };
                    app.update(cx, |app, cx| {
                        let Some(form) = app.settings_form.as_ref() else {
                            return;
                        };
                        // Owned first: the borrow of the form must end
                        // before `save_llm_config` takes `app` mutably.
                        let base_url = form.base_url.read(cx).value().to_string();
                        let model = form.model.read(cx).value().to_string();
                        let api_key = form.api_key.read(cx).value().to_string();
                        let api_type = form.api_type.clone();
                        let reasoning = form.reasoning.clone();
                        app.save_llm_config(
                            &api_type,
                            &base_url,
                            &model,
                            &api_key,
                            &reasoning,
                            cx,
                        );
                    });
                }),
        )
        .into_any_element()
}

/// The UI tab (§6.6): theme, diff view mode, syntax highlighting.
fn ui_tab(app: &RediffApp) -> gpui_kit::AnyElement {
    let Some(form) = app.settings_form.as_ref() else {
        return div().into_any_element();
    };
    let weak = app.weak.clone();
    let theme_select = form.theme_select.clone();
    let diff_mode_select = form.diff_mode_select.clone();

    v_flex()
        .flex_1()
        .min_h_0()
        .gap_4()
        .child(
            v_flex()
                .gap_1()
                .child(div().text_sm().child("Theme"))
                .child(div().w(rems(20.)).child(Select::new(&theme_select))),
        )
        .child(
            v_flex()
                .gap_1()
                .child(div().text_sm().child("Diff view mode"))
                .child(div().w(rems(16.)).child(Select::new(&diff_mode_select))),
        )
        .child(
            v_flex()
                .gap_1()
                .child(div().text_sm().child("Syntax highlighting"))
                .child(
                    Switch::new("syntax-highlight")
                        .checked(app.ui.syntax_highlight)
                        .label("Highlight code in the diff viewer")
                        .on_change(move |on, _, cx| {
                            if let Some(app) = weak.as_ref().and_then(gpui_kit::WeakEntity::upgrade) {
                                app.update(cx, |app, cx| app.set_syntax_highlight(*on, cx));
                            }
                        }),
                ),
        )
        .into_any_element()
}