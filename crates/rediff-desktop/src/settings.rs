//! UI settings: `settings.json` under
//! `dirs::cache_dir()/rediff-desktop/` — theme, diff view mode, syntax
//! highlighting, the Options menu's Tests filter, and line wrapping.
//! Defaults: system/default theme, Unified, highlighting on, every chunk
//! shown, no wrapping.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::recent::store_dir;

/// How the diff viewer lays out a chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiffModePref {
    #[default]
    Unified,
    Split,
    /// Split by default; a chunk whose every file carries only additions
    /// or only deletions renders unified — the missing side would
    /// otherwise be a column of empty cells. The decision is made per
    /// chunk: the component carries one mode per diff state, the
    /// granularity a chunk installs at.
    Dynamic,
}

impl DiffModePref {
    /// The TOML spelling — the serde rename; the round-trip test pins it
    /// to the derive.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Unified => "unified",
            Self::Split => "split",
            Self::Dynamic => "dynamic",
        }
    }

    /// Parse the TOML spelling; anything unknown stands at the default.
    pub fn from_spelling(spelling: &str) -> Self {
        match spelling {
            "split" => Self::Split,
            "dynamic" => Self::Dynamic,
            _ => Self::default(),
        }
    }
}

/// Which hunks the review stack shows, by test content (the Options
/// menu's Tests submenu). A hunk is a test hunk when its chunk lists it
/// in `test_hunks`; the filter slices each shown chunk's diff down to
/// the hunks that pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TestsFilter {
    /// Show every hunk — test hunks included (the default).
    #[default]
    With,
    /// Hide test hunks; a chunk left with only test hunks drops out.
    Without,
    /// Show only test hunks; a chunk without them drops out.
    Only,
}

impl TestsFilter {
    /// The TOML spelling — the serde rename; the round-trip test pins it
    /// to the derive.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::With => "with",
            Self::Without => "without",
            Self::Only => "only",
        }
    }

    /// Parse the TOML spelling; anything unknown stands at the default.
    pub fn from_spelling(spelling: &str) -> Self {
        match spelling {
            "without" => Self::Without,
            "only" => Self::Only,
            _ => Self::default(),
        }
    }
}

/// The persisted UI preferences.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    /// A gpui-component theme name from the registry; `None` is the
    /// built-in default theme for the current mode.
    pub theme: Option<String>,
    pub diff_mode: DiffModePref,
    pub syntax_highlight: bool,
    /// The Options menu's Tests filter over the review stack.
    pub tests_filter: TestsFilter,
    /// Wrap long diff lines at the pane width instead of scrolling
    /// them horizontally.
    pub wrap: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            theme: None,
            diff_mode: DiffModePref::Unified,
            syntax_highlight: true,
            tests_filter: TestsFilter::With,
            wrap: false,
        }
    }
}

impl UiSettings {
    /// Load from `cache_dir()/rediff-desktop/settings.json`; missing,
    /// unreadable, or corrupt falls back to the defaults.
    pub fn load() -> Self {
        let Some(path) = settings_path() else {
            return Self::default();
        };
        fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = settings_path() else {
            // No cache directory on this platform: settings are not kept.
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        if let Err(err) = fs::create_dir_all(parent) {
            tracing::warn!("the settings directory could not be created: {err}");
            return;
        }
        match serde_json::to_string_pretty(self) {
            Ok(raw) => {
                if let Err(err) = fs::write(path, raw) {
                    tracing::warn!("the settings file could not be written: {err}");
                }
            }
            Err(err) => tracing::warn!("the settings could not be serialized: {err}"),
        }
    }
}

fn settings_path() -> Option<PathBuf> {
    store_dir().map(|dir| dir.join("settings.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_unified_and_highlighted() {
        let settings = UiSettings::default();
        assert_eq!(settings.diff_mode, DiffModePref::Unified);
        assert!(settings.syntax_highlight);
        assert_eq!(settings.theme, None);
        assert_eq!(settings.tests_filter, TestsFilter::With);
        assert!(!settings.wrap);
    }

    #[test]
    fn a_partial_file_falls_back_per_field() {
        let parsed: UiSettings =
            serde_json::from_str(r#"{"syntax_highlight": false}"#).expect("parses");
        assert!(!parsed.syntax_highlight);
        // The untouched fields keep their defaults.
        assert_eq!(parsed.diff_mode, DiffModePref::Unified);
        assert_eq!(parsed.tests_filter, TestsFilter::With);
        assert!(!parsed.wrap);
        assert_eq!(parsed.theme, None);
    }

    #[test]
    fn the_options_menu_settings_round_trip() {
        let raw = r#"{"tests_filter": "only", "wrap": true}"#;
        let parsed: UiSettings = serde_json::from_str(raw).expect("parses");
        assert_eq!(parsed.tests_filter, TestsFilter::Only);
        assert!(parsed.wrap);
        // The same values survive a save/load round trip.
        let back: UiSettings =
            serde_json::from_str(&serde_json::to_string(&parsed).expect("serializes"))
                .expect("parses again");
        assert_eq!(back.tests_filter, TestsFilter::Only);
        assert!(back.wrap);
    }

    #[test]
    fn the_dynamic_diff_style_round_trips() {
        let raw = r#"{"diff_mode": "dynamic"}"#;
        let parsed: UiSettings = serde_json::from_str(raw).expect("parses");
        assert_eq!(parsed.diff_mode, DiffModePref::Dynamic);
        // The value survives a save/load round trip.
        let back: UiSettings =
            serde_json::from_str(&serde_json::to_string(&parsed).expect("serializes"))
                .expect("parses again");
        assert_eq!(back.diff_mode, DiffModePref::Dynamic);
    }

    #[test]
    fn the_spellings_match_the_serde_renames() {
        for mode in [
            DiffModePref::Unified,
            DiffModePref::Split,
            DiffModePref::Dynamic,
        ] {
            assert_eq!(
                serde_json::to_string(&mode).expect("serializes"),
                format!("\"{}\"", mode.as_str()),
            );
            assert_eq!(DiffModePref::from_spelling(mode.as_str()), mode);
        }
        for filter in [TestsFilter::With, TestsFilter::Without, TestsFilter::Only] {
            assert_eq!(
                serde_json::to_string(&filter).expect("serializes"),
                format!("\"{}\"", filter.as_str()),
            );
            assert_eq!(TestsFilter::from_spelling(filter.as_str()), filter);
        }
        // Unknown spellings stand at the defaults.
        assert_eq!(
            DiffModePref::from_spelling("nonsense"),
            DiffModePref::default()
        );
        assert_eq!(
            TestsFilter::from_spelling("nonsense"),
            TestsFilter::default()
        );
    }
}
