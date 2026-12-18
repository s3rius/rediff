//! The Settings view (§6.6): the settings component's page — three pages,
//! LLM configuration, UI settings and About, each a set of groups of
//! items. The LLM form holds its values until Save; the UI settings apply
//! as they change.

use gpui_kit::{
    Context, Entity, SharedString, WeakEntity,
    component::{
        ActiveTheme as _, IconName, Sizable as _,
        button::Button,
        h_flex,
        input::{Input, InputState},
        setting::{SettingField, SettingGroup, SettingItem, SettingPage, Settings},
        theme::ThemeRegistry,
        v_flex,
    },
    div,
    prelude::*,
    rems,
};

use crate::{
    entity,
    screens::settings::{LlmForm, SettingsScreen},
    settings::{DiffModePref, TestsFilter},
};

pub fn render(screen: &SettingsScreen, cx: &Context<SettingsScreen>) -> impl IntoElement {
    // The config path and the gate status live with the root; snapshot the
    // pieces this view needs as owned values. The root handle is always set
    // before the first render; the fallback stands in rather than panic.
    let (config_path, gate_status) = entity::read_weak(screen.weak.as_ref(), cx, |root| {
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
            h_flex()
                .flex_none()
                .items_center()
                .child(
                    div()
                        .text_lg()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .child("Settings"),
                ),
        )
        // Three pages: the search box would match a handful of settings —
        // leave it out (the component's own guidance for small sets).
        .child(
            div().flex_1().min_h_0().child(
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
                        about_page(cx),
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
            SettingGroup::new().title("Provider").items(vec![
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
                        form_input(
                            weak_self,
                            |form| form.model.clone(),
                            |form, val| {
                                form.model = val;
                            },
                        ),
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

/// The UI settings page (§6.6): theme, the diff viewer's style, line
/// wrapping, the Tests filter, and highlighting — each applied and
/// persisted as it changes.
fn ui_page(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    cx: &Context<SettingsScreen>,
) -> SettingPage {
    SettingPage::new("UI settings")
        .icon(IconName::Palette)
        .groups(vec![
            SettingGroup::new().title("Appearance").item(
                SettingItem::new("Theme", theme_field(weak_self, cx))
                    .description("Follow the system appearance, or pin a theme."),
            ),
            SettingGroup::new().title("Diff viewer").items(vec![
                SettingItem::new("Diff style", diff_mode_field(weak_self))
                    .description("How the diff viewer lays out a chunk."),
                SettingItem::new("Wrap lines", wrap_field(weak_self))
                    .description("Wrap long diff lines at the pane width."),
                SettingItem::new("Tests in diffs", tests_field(weak_self))
                    .description("Show every hunk, hide the test hunks, or show only them."),
                SettingItem::new("Syntax highlighting", syntax_field(weak_self))
                    .description("Highlight code in the diff viewer."),
            ]),
        ])
}

/// The About page (§3 #17): the app's identity — moved here from the top
/// menu's old About dialog. The tagline rides the page description; the
/// version is the one item the group carries.
fn about_page(cx: &Context<SettingsScreen>) -> SettingPage {
    let muted = cx.theme().muted_foreground;
    SettingPage::new("About")
        .icon(IconName::Info)
        .description(
            "Code review, chunk by chunk — diffs split into LLM-grouped, readable reviews.",
        )
        .groups(vec![SettingGroup::new().item(SettingItem::new(
            "Version",
            SettingField::render(move |_options, _window, _cx| {
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(env!("CARGO_PKG_VERSION"))
            }),
        ))])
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

/// The diff style dropdown (Unified | Split | Dynamic): applied and
/// persisted as it changes; open review pages pick the setting up when
/// they render. Dynamic resolves per chunk — split by default, unified
/// when the chunk's files carry only additions or only deletions.
fn diff_mode_field(weak_self: Option<&WeakEntity<SettingsScreen>>) -> SettingField<SharedString> {
    let options = vec![
        ("unified".into(), "Unified".into()),
        ("split".into(), "Split".into()),
        ("dynamic".into(), "Dynamic".into()),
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
                    DiffModePref::Dynamic => "dynamic",
                }
                .into()
            })
            .unwrap_or_default()
        },
        move |val: SharedString, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |screen, cx| {
                let mode = match val.as_str() {
                    "split" => DiffModePref::Split,
                    "dynamic" => DiffModePref::Dynamic,
                    _ => DiffModePref::Unified,
                };
                screen.set_diff_mode(mode, cx);
            });
        },
    )
}

/// The wrap-lines switch: long diff lines wrap at the pane width
/// instead of scrolling horizontally. Applied and persisted as it
/// flips; open review pages pick the setting up when they render.
fn wrap_field(weak_self: Option<&WeakEntity<SettingsScreen>>) -> SettingField<bool> {
    let weak_read = weak_self.cloned();
    let weak_write = weak_self.cloned();
    SettingField::switch(
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |screen| screen.ui.wrap).unwrap_or_default()
        },
        move |val: bool, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |screen, cx| {
                screen.set_wrap(val, cx);
            });
        },
    )
}

/// The Tests-in-diffs dropdown: which hunks the review stack shows, by
/// test content — Show (every hunk), Hide (test hunks out; a chunk left
/// with only test hunks drops out), Only tests (test hunks in; a chunk
/// without them drops out). Applied and persisted as it changes; the
/// value is the same one the review page's Options menu writes.
fn tests_field(weak_self: Option<&WeakEntity<SettingsScreen>>) -> SettingField<SharedString> {
    let options = vec![
        ("with".into(), "Show".into()),
        ("without".into(), "Hide".into()),
        ("only".into(), "Only tests".into()),
    ];
    let weak_read = weak_self.cloned();
    let weak_write = weak_self.cloned();
    SettingField::dropdown(
        options,
        move |cx: &gpui_kit::App| {
            entity::read_weak(weak_read.as_ref(), cx, |screen| {
                match screen.ui.tests_filter {
                    TestsFilter::With => "with",
                    TestsFilter::Without => "without",
                    TestsFilter::Only => "only",
                }
                .into()
            })
            .unwrap_or_default()
        },
        move |val: SharedString, cx: &mut gpui_kit::App| {
            entity::with_weak(weak_write.as_ref(), cx, |screen, cx| {
                let filter = match val.as_str() {
                    "without" => TestsFilter::Without,
                    "only" => TestsFilter::Only,
                    _ => TestsFilter::With,
                };
                screen.set_tests_filter(filter, cx);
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
