//! The CLI's error surface (PLAN.md §12): everything that can end a run
//! outside of usage errors, plus the exit-code mapping.

use rediff_core::RediffError;
use thiserror::Error;

/// Exit code for a diff over `[diffs].max_tokens` — distinct from the
/// generic failure because the fix is on the caller's side, not a bug.
pub const EXIT_TOO_LARGE: u8 = 3;

#[derive(Debug, Error)]
pub enum CliError {
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    #[error("git error: {0}")]
    Git(String),
    #[error(transparent)]
    Core(#[from] RediffError),
    /// The review interface could not take the terminal — most often a
    /// non-interactive run without `--output-dir`.
    #[error(
        "cannot run the interactive review ({source}) — use --output-dir for non-interactive output"
    )]
    Review {
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl CliError {
    /// The exit code for this failure (§12): 1 for everything except the
    /// too-large diff; usage (2) never reaches here.
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::Core(RediffError::TooLarge { .. }) => EXIT_TOO_LARGE,
            _ => 1,
        }
    }
}
