//! The Settings view (§6.6): the settings component's page — two pages,
//! LLM configuration and UI settings, each a set of groups of items. The
//! LLM form holds its values until Save; the UI settings apply as they
//! change.

use gpui_kit::{
    Context, Entity, SharedString, WeakEntity, div, prelude::*, rems,
    component::{
        ActiveTheme as _, IconName, Sizable as _,
        button::Button,
        button::ButtonVariants as _,
        h_flex,
        input::{Input, InputState},
        setting::{SettingField, SettingGroup, SettingItem, SettingPage, Settings},
        theme::ThemeRegistry,
        v_flex,
    },
};

use crate::{
    entity,
    screens::settings::{LlmForm, SettingsScreen},
    settings::DiffModePref,
};

pub fn render(
    screen: &SettingsScreen,
    cx: &Context<SettingsScreen>,
) -> impl IntoElement {
    let weak_self = screen.weak_self.clone();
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
                            .icon(IconName::ArrowLeft)
                            .tooltip("Back")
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
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .child("Settings"),
                ),
        )
        // Two pages: the search box would match a handful of settings —
        // leave it out (the component's own guidance for small sets).
        .child(
            div()
                .flex_1()
                .min_h_0()
                .child(
                    Settings::new("rediff-settings")
                        .searchable(false)
                        .pages(vec![
                            llm_page(
                                screen.weak_self.as_ref(),
                                &screen.api_key,
                                config_path,
                                gate_status,
                                cx,
                            ),
                            ui_page(screen.weak_self.as_ref(), cx),
                        ]),
                ),
        )
}

/// The LLM configuration page (§6.6): the provider and reasoning level,
/// the connection fields with the config file and gate status below
/// them, and the Save row. The form's values stay pending until Save
/// writes them to the config file.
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
            SettingGroup::new()
                .title("Provider")
                .items(vec![
                    SettingItem::new(
                        "Provider",
                        form_dropdown(
                            weak_self,
                            vec![
                                ("openai".into(), "OpenAI".into()),
                                ("anthropic".into(), "Anthropic".into()),
                            ],
                            |form| form.api_type.clone(),
                            |form, val| form.api_type = val,
                        ),
                    )
                    .description("The API family the endpoint speaks."),
                    SettingItem::new(
                        "Reasoning level",
                        form_dropdown(
                            weak_self,
                            vec![
                                ("low".into(), "Low".into()),
                                ("medium".into(), "Medium".into()),
                                ("high".into(), "High".into()),
                                ("xhigh".into(), "XHigh".into()),
                            ],
                            |form| form.reasoning.clone(),
                            |form, val| form.reasoning = val,
                        ),
                    )
                    .description("How much the model reasons before answering."),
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
                        form_input(weak_self, |form| form.model.clone(), |form, val| {
                            form.model = val;
                        }),
                    )
                    .description("The model to run reviews with."),
                    SettingItem::new("API key", api_key_field(api_key))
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

/// The UI settings page (§6.6): theme, diff view mode, syntax
/// highlighting — each applied and persisted as it changes.
fn ui_page(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    cx: &Context<SettingsScreen>,
) -> SettingPage {
    SettingPage::new("UI settings")
        .icon(IconName::Palette)
        .groups(vec![
            SettingGroup::new()
                .title("Appearance")
                .item(
                    SettingItem::new("Theme", theme_field(weak_self, cx))
                        .description("Follow the system appearance, or pin a theme."),
                ),
            SettingGroup::new()
                .title("Diff viewer")
                .items(vec![
                    SettingItem::new(
                        "Diff view mode",
                        diff_mode_field(weak_self),
                    )
                    .description("How the diff viewer lays out a chunk."),
                    SettingItem::new(
                        "Syntax highlighting",
                        syntax_field(weak_self),
                    )
                    .description("Highlight code in the diff viewer."),
                ]),
        ])
}

// ----------------------------------------------------------------------
// The fields
// ----------------------------------------------------------------------

/// A dropdown over one of the LLM form's string fields: the value and
/// set closures travel through the screen's handle. The set notifies —
/// the dropdown's label reads the value at render time.
fn form_dropdown(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    options: Vec<(SharedString, SharedString)>,
    read: fn(&LlmForm) -> String,
    write: fn(&mut LlmForm, String),
) -> SettingField<SharedString> {
    let weak_read = weak_self.cloned();
    let weak_write = weak_self.cloned();
    SettingField::dropdown(
        options,
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |screen| {
                read(&screen.llm_form).into()
            })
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

/// The API-key field: the built-in input cannot mask, so it renders the
/// screen's masked input entity directly (§6.6).
fn api_key_field(api_key: &Entity<InputState>) -> SettingField<SharedString> {
    let input = api_key.clone();
    SettingField::render(move |_options, _window, _cx| {
        Input::new(&input).w(rems(16.)).mask_toggle()
    })
}

/// The Save row (§6.6): reads the form, writes the config file, lets the
/// root reload it and re-check the gate.
fn save_item(weak_self: Option<&WeakEntity<SettingsScreen>>) -> SettingItem {
    let weak = weak_self.cloned();
    SettingItem::render(move |options, _window, _cx| {
        // The render closure runs on every frame — the click handler
        // takes its own handle per run.
        let weak = weak.clone();
        h_flex()
            .w_full()
            .justify_end()
            .child(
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
    weak_self: Option<&WeakEntity<SettingsScreen>>,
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
    let weak_read = weak_self.cloned();
    let weak_write = weak_self.cloned();
    SettingField::scrollable_dropdown(
        options,
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |screen| {
                screen.ui.theme.as_deref().unwrap_or("").into()
            })
            .unwrap_or_default()
        },
        move |val: SharedString, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |screen, cx| {
                let name = (!val.is_empty()).then(|| val.to_string());
                screen.set_theme(name.as_deref(), cx);
            });
        },
    )
}

/// The diff view mode dropdown: applied and persisted as it changes;
/// open review pages pick the setting up when they render.
fn diff_mode_field(weak_self: Option<&WeakEntity<SettingsScreen>>) -> SettingField<SharedString> {
    let options = vec![
        ("unified".into(), "Unified".into()),
        ("split".into(), "Split".into()),
    ];
    let weak_read = weak_self.cloned();
    let weak_write = weak_self.cloned();
    SettingField::dropdown(
        options,
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |screen| {
                match screen.ui.diff_mode {
                    DiffModePref::Unified => "unified",
                    DiffModePref::Split => "split",
                }
                .into()
            })
            .unwrap_or_default()
        },
        move |val: SharedString, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |screen, cx| {
                let mode = match val.as_str() {
                    "split" => DiffModePref::Split,
                    _ => DiffModePref::Unified,
                };
                screen.set_diff_mode(mode, cx);
            });
        },
    )
}

/// The syntax-highlighting switch: applied and persisted as it flips.
fn syntax_field(weak_self: Option<&WeakEntity<SettingsScreen>>) -> SettingField<bool> {
    let weak_read = weak_self.cloned();
    let weak_write = weak_self.cloned();
    SettingField::switch(
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |screen| screen.ui.syntax_highlight)
                .unwrap_or_default()
        },
        move |val: bool, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |screen, cx| {
                screen.set_syntax_highlight(val, cx);
            });
        },
    )
}