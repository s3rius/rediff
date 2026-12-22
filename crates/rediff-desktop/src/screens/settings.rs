//! The Settings screen: the LLM configuration form and the global UI
//! settings. The screen owns the form's pending values — what the fields
//! hold until Save writes them to the config file — and performs the
//! saves. The persisted UI settings live on the root (every screen reads
//! them); this screen is the surface that edits them. Only genuinely
//! cross-screen effects travel to the root: the theme swap, the config
//! reload + gate re-check, and the toasts.

use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, Render, SharedString, WeakEntity, Window,
    component::{
        ActiveTheme as _, IconName, Sizable as _,
        button::Button,
        h_flex,
        input::{Input, InputState},
        setting::{
            NumberFieldOptions, SettingField, SettingGroup, SettingItem, SettingPage, Settings,
        },
        theme::ThemeRegistry,
        v_flex,
    },
    div,
    prelude::*,
    rems,
};
use rediff_core::config::{LLMApiType, RediffConfig};
use rig::completion::Effort as Reasoning;
use secrecy::ExposeSecret as _;

use crate::{
    app::{RediffApp, Toast},
    config, entity,
    settings::{DiffModePref, TestsFilter},
};

/// The LLM form's pending values: what the fields hold until Save writes
/// them to the config file. The screen outlives its place on the stack,
/// so unsaved edits survive navigation.
pub struct LlmForm {
    pub api_type: LLMApiType,
    pub reasoning: Reasoning,
    pub base_url: String,
    pub model: String,
}

impl LlmForm {
    fn from_config(config: &RediffConfig) -> Self {
        Self {
            api_type: config.llm.api_type,
            reasoning: config.llm.reasoning,
            base_url: config.llm.base_url.clone(),
            model: config.llm.model.clone(),
        }
    }
}

/// The provider and reasoning options the dropdowns offer, in menu
/// order: (variant, label). The dropdown round-trips the variant's
/// config spelling ([`api_type_str`] / [`reasoning_str`]).
const API_TYPE_OPTIONS: [(LLMApiType, &str); 2] = [
    (LLMApiType::OpenAI, "OpenAI"),
    // The core's spelling is `Antropic` (sic) — the serde name is
    // `"antropic"`, the same one `config.default.toml` ships.
    (LLMApiType::Antropic, "Anthropic"),
];
const REASONING_OPTIONS: [(Reasoning, &str); 6] = [
    (Reasoning::Minimal, "Minimal"),
    (Reasoning::Low, "Low"),
    (Reasoning::Medium, "Medium"),
    (Reasoning::High, "High"),
    (Reasoning::XHigh, "XHigh"),
    (Reasoning::Max, "Max"),
];

/// The provider as its config spelling — the serde rename the TOML uses.
/// [`api_type_spelling_matches_serde`] pins it to the derive.
const fn api_type_str(api_type: LLMApiType) -> &'static str {
    match api_type {
        LLMApiType::OpenAI => "openai",
        LLMApiType::Antropic => "antropic",
    }
}

fn api_type_from(spelling: &str) -> LLMApiType {
    match spelling {
        "antropic" => LLMApiType::Antropic,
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
    /// The API-key input — its own entity because the settings component's
    /// built-in input field cannot mask; Save reads it.
    api_key: Entity<InputState>,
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
        let api_key = cx.new(|cx| {
            let mut input = InputState::new(window, cx).masked(true);
            input.set_value(config.llm.api_key.expose_secret().to_owned(), window, cx);
            input
        });
        Self {
            weak,
            weak_self: None,
            llm_form,
            timeouts_form,
            api_key,
        }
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
            // Four pages: the search box would match a handful of
            // settings — leave it out (the component's own guidance for
            // small sets).
            .child(
                div().flex_1().min_h_0().child(
                    Settings::new("rediff-settings")
                        .searchable(false)
                        .pages(vec![
                            llm_page(
                                self.weak_self.as_ref(),
                                &self.api_key,
                                config_path,
                                gate_status,
                                cx,
                            ),
                            lsp_timeouts_page(self.weak_self.as_ref(), cx),
                            ui_page(self.weak.as_ref(), cx),
                            about_page(cx),
                        ]),
                ),
            )
    }
}

/// The LLM configuration page: the provider and reasoning level, the
/// connection fields with the config file and gate status below them,
/// and the Save row. The form's values stay pending until Save writes
/// them to the config file.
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

/// The language-servers page: the LSP timeouts — how long a server may
/// take to start and how long each request may take — and the Save row.
/// The values stay pending until Save writes them to the config file.
fn lsp_timeouts_page(
    weak_self: Option<&WeakEntity<SettingsScreen>>,
    _cx: &Context<SettingsScreen>,
) -> SettingPage {
    SettingPage::new("Language servers")
        .icon(IconName::Cpu)
        .description("How long rediff waits for language servers to start and answer.")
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
        ])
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
/// is the one item the group carries.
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
                    // build.rs emits REDIFF_VERSION: the release tag in CI,
                    // the workspace version for plain builds.
                    .child(env!("REDIFF_VERSION"))
            }),
        ))])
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

/// The API-key field: the built-in input cannot mask, so it renders the
/// screen's masked input entity directly.
fn api_key_field(api_key: &Entity<InputState>) -> SettingField<SharedString> {
    let input = api_key.clone();
    SettingField::render(move |_options, _window, _cx| {
        Input::new(&input).w(rems(16.)).mask_toggle()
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
}
