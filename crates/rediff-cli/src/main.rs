//! `rediff` — CLI presentation layer (PLAN.md §4).
//!
//! Scaffolding stage: the argument shape (`rediff <ref>`) only. Config loading
//! (~/.config/rediff via XDG + `REDIFF_CONFIG` / `REDIFF_LLM_*` env overrides),
//! the interactive review loop (ratatui picker + difft) and `--output-dir`
//! land with later roadmap steps; the splitting pipeline itself is not wired
//! up yet either.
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

use std::process::ExitCode;

/// Exit code for command-line usage errors.
const USAGE_EXIT: u8 = 2;

const USAGE: &str = "\
usage: rediff <ref>

Split the diff between the working tree and <ref> into reviewable chunks.

Arguments:
  <ref>  git ref to diff against (the working tree is the post-change state)
";

fn main() -> ExitCode {
    init_logging();

    let mut args = std::env::args().skip(1);

    match (args.next(), args.next()) {
        (Some(arg), None) if arg == "-h" || arg == "--help" => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        (Some(arg), None) if !arg.starts_with('-') => {
            // `rediff <ref>`: the pipeline lands in a later roadmap step (§16).
            tracing::error!("not implemented yet (requested ref: {arg:?})");
            ExitCode::FAILURE
        }
        _ => {
            eprint!("{USAGE}");
            ExitCode::from(USAGE_EXIT)
        }
    }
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
