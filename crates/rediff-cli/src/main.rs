//! `rediff` — CLI presentation layer (PLAN.md §4).
//!
//! The whole file is frontend wiring: argument parsing, config loading (§6),
//! the `split_diffs` call, and one of the two output modes — the interactive
//! review loop (ratatui picker + difft/git viewer) or `--output-dir`.
//! Exit codes (§12): 0 success, 1 runtime failure, 2 usage, 3 diff too
//! large.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![allow(unexpected_cfgs)]
#![warn(
    // Base lints.
    clippy::all,
    // Some pedantic lints.
    clippy::pedantic,
    // New lints which are cool.
    clippy::nursery,
)]
#![
    allow(
        // I don't care about this.
        clippy::module_name_repetitions,
        // Yo, the hell you should put
        // it in docs, if signature is clear as sky.
        clippy::missing_errors_doc
    )
]

mod args;
mod config;
mod error;
mod output;
mod pager;
mod review;

use std::path::PathBuf;
use std::process::{Command, ExitCode};

use rediff_core::{DiffSource, split_diffs};

use crate::error::CliError;

/// Exit code for command-line usage errors.
const USAGE_EXIT: u8 = 2;

const USAGE: &str = "\
usage: rediff <ref> [--output-dir <path>]

Split the diff between the working tree and <ref> into reviewable chunks.

Arguments:
  <ref>                 git ref to diff against (the working tree is the post-change state)

Options:
      --output-dir <p>  non-interactive: write each chunk as <p>/0001-<title>.diff,
                        0002-<title>.diff, … in stack order
  -h, --help            print this help
";

fn main() -> ExitCode {
    init_logging();

    let args = match args::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(args::Error::Help) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(args::Error::Usage) => {
            eprint!("{USAGE}");
            return ExitCode::from(USAGE_EXIT);
        }
    };

    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("rediff: {err}");
            ExitCode::from(err.exit_code())
        }
    }
}

/// Config (§6) → repo root → pipeline → one of the two output modes (§4).
fn run(args: &args::Args) -> Result<(), CliError> {
    let config = config::load()?;
    let repo = repo_root()?;
    let stack = tokio::runtime::Runtime::new()?.block_on(split_diffs(
        config,
        DiffSource::Ref(args.reference.clone()),
        &repo,
    ))?;

    // Interactive review is the default; --output-dir is the scripting
    // mode (§4).
    args.output_dir.as_deref().map_or_else(
        || review::run(&repo, &stack),
        |dir| output::write_chunks(dir, &stack),
    )
}

/// The repository root: diff paths are repo-root-relative and routing walks
/// root markers up to the root, so an invocation from a subdirectory
/// resolves to the top level first.
fn repo_root() -> Result<PathBuf, CliError> {
    let cwd = std::env::current_dir()?;
    let output = Command::new("git")
        .arg("-C")
        .arg(&cwd)
        .arg("rev-parse")
        .arg("--show-toplevel")
        .output()?;
    if !output.status.success() {
        return Err(CliError::Git("not inside a git repository".to_owned()));
    }
    let root = String::from_utf8_lossy(&output.stdout);
    Ok(PathBuf::from(root.trim()))
}

/// Install the log subscriber: logs go to stderr (stdout stays for program
/// output like usage), `RUST_LOG` selects the level, `warn` is the default.
fn init_logging() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
}
