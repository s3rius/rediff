//! The Settings view (§6.6): two tabs — LLM configuration (edits the
//! CLI-compatible config file) and UI settings (theme, diff viewer).

use gpui_kit::{
    Context, Entity, FontWeight, WeakEntity, Window, div, prelude::*, rems,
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
    entity,
    screens::settings::{SettingsScreen, SettingsTab},
    settings::{DiffModePref, UiSettings},
};

/// The settings form's entities — created once, at app startup.
#[derive(Clone)]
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
    pub fn build(
        config: &rediff_core::RediffConfig,
        ui: &UiSettings,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) -> Self {
        let api_items = vec![
            OptionItem::new("OpenAI", "openai"),
            OptionItem::new("Anthropic", "anthropic"),
        ];
        let api_type = match config.llm.api_type {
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
        let reasoning = reasoning_str(config).to_owned();
        let reasoning_pos = position_of(&reasoning_items, &reasoning);

        let base_url = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(config.llm.base_url.clone(), window, cx);
            input
        });
        let model = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(config.llm.model.clone(), window, cx);
            input
        });
        let api_key = cx.new(|cx| {
            let mut input = InputState::new(window, cx).masked(true);
            input.set_value(config.llm.api_key.expose_secret().to_owned(), window, cx);
            input
        });

        let theme_items = theme_items(cx);
        // Row 0 is "System" — the follow-the-OS entry, shown whenever no
        // explicit theme is pinned.
        let system_row = gpui_kit::component::IndexPath::new(0);
        let theme_pos = Some(
            ui.theme
                .as_deref()
                .and_then(|name| position_of(&theme_items, name))
                .unwrap_or(system_row),
        );

        let diff_mode_items = vec![
            OptionItem::new("Unified", "unified"),
            OptionItem::new("Split", "split"),
        ];
        let diff_mode = match ui.diff_mode {
            DiffModePref::Unified => "unified",
            DiffModePref::Split => "split",
        };
        let diff_mode_pos = position_of(&diff_mode_items, diff_mode);

        Self {
            api_type: api_type.to_owned(),
            reasoning,
            api_type_select: select(api_items, api_pos, window, cx),
            base_url,
            model,
            api_key,
            reasoning_select: select(reasoning_items, reasoning_pos, window, cx),
            theme_select: select(theme_items, theme_pos, window, cx),
            diff_mode_select: select(diff_mode_items, diff_mode_pos, window, cx),
        }
    }
}

/// One select entity: the items plus the initially selected row.
fn select(
    items: Vec<OptionItem>,
    selected: Option<gpui_kit::component::IndexPath>,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) -> Entity<SelectState<OptionDelegate>> {
    cx.new(|cx| SelectState::new(OptionDelegate { items }, selected, window, cx))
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

pub fn render(
    screen: &SettingsScreen,
    cx: &Context<SettingsScreen>,
) -> impl IntoElement {
    let weak_self = screen.weak_self.clone();
    let tab = screen.tab;
    let highlight = screen.ui.syntax_highlight;
    // The gate state and the config path live with the root; snapshot the
    // pieces this view needs as owned values.
    // The root handle is always set before the first render; the fallback
    // keeps the back button hidden rather than panic.
    let (config_path, gate, gate_status) = entity::read_weak(screen.weak.as_ref(), cx, |root| {
        let gate_status = if root.gate_missing.is_empty() {
            "The LLM is configured — the gate is open.".to_owned()
        } else {
            format!(
                "Not configured yet (missing: {}) — the app stays here until it validates.",
                root.gate_missing.join(", ")
            )
        };
        (
            root.config_path.to_string_lossy().to_string(),
            root.gate_blocking,
            gate_status,
        )
    })
    .unwrap_or_else(|| (String::new(), true, String::new()));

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
                            .on_click({
                                let weak_self = weak_self.clone();
                                move |_, _, cx| {
                                    entity::with_weak(weak_self.as_ref(), cx, SettingsScreen::go_back);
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
                .on_click({
                    let weak_self = weak_self.clone();
                    move |ix, _, cx| {
                        let tab = if *ix == 0 {
                            SettingsTab::Llm
                        } else {
                            SettingsTab::Ui
                        };
                        entity::with_weak(weak_self.as_ref(), cx, |screen, cx| screen.set_tab(tab, cx));
                    }
                })
                .child(Tab::new().label("LLM configuration"))
                .child(Tab::new().label("UI settings")),
        )
        .when(tab == SettingsTab::Llm, |this| {
            this.child(llm_tab(
                &screen.form,
                weak_self.clone(),
                config_path,
                gate_status,
                cx,
            ))
        })
        .when(tab == SettingsTab::Ui, |this| {
            this.child(ui_tab(&screen.form, weak_self, highlight))
        })
}

/// The LLM tab (§6.6): provider, base URL, model, masked API key,
/// reasoning — plus the config file path and the gate status.
fn llm_tab(
    form: &SettingsForm,
    weak_self: Option<WeakEntity<SettingsScreen>>,
    config_path: String,
    gate_status: String,
    cx: &Context<SettingsScreen>,
) -> gpui_kit::AnyElement {
    let base_url = form.base_url.clone();
    let model = form.model.clone();
    let api_key = form.api_key.clone();
    let api_type_select = form.api_type_select.clone();
    let reasoning_select = form.reasoning_select.clone();
    let muted = cx.theme().muted_foreground;

    v_flex()
        .flex_1()
        .min_h_0()
        .gap_3()
        .overflow_y_scrollbar()
        .child(
            v_flex()
                .gap_1()
                .child(div().text_sm().text_color(muted).child("Config file"))
                .child(div().text_sm().child(config_path))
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
                    // The screen reads its own form entities and writes the
                    // config file; only the reload crosses to the root.
                    entity::with_weak(weak_self.as_ref(), cx, |screen, cx| screen.save_llm(cx));
                }),
        )
        .into_any_element()
}

/// The UI tab (§6.6): theme, diff view mode, syntax highlighting.
fn ui_tab(
    form: &SettingsForm,
    weak_self: Option<WeakEntity<SettingsScreen>>,
    highlight: bool,
) -> gpui_kit::AnyElement {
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
                        .checked(highlight)
                        .label("Highlight code in the diff viewer")
                        .on_change(move |on, _, cx| {
                            entity::with_weak(weak_self.as_ref(), cx, |screen, cx| {
                                screen.set_syntax_highlight(*on, cx);
                            });
                        }),
                ),
        )
        .into_any_element()
}