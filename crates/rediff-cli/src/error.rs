//! The CLI's error surface: everything that can end a run outside of
//! usage errors — clap owns those and their exit code. Every runtime
//! failure exits 1.

use rediff_core::RediffError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CliError {
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    #[error(transparent)]
    Git(#[from] crate::git::GitError),
    #[error(transparent)]
    Core(#[from] RediffError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
