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
mod cache;
mod config;
mod error;
mod filter;
mod output;
mod pager;
mod review;
mod xdg;

use std::path::PathBuf;
use std::process::{Command, ExitCode};

use clap::Parser;

use rediff_core::{DiffSource, fetch_diff, split_diffs};
use tracing_subscriber::filter::LevelFilter;

use crate::error::CliError;
use crate::pager::Pager;

fn main() -> ExitCode {
    // clap owns help, usage errors, and their exit codes: 0 for help
    // (stdout), 2 for usage errors (stderr).
    let args = match args::Args::try_parse() {
        Ok(args) => args,
        Err(err) => {
            let _ = err.print();
            return ExitCode::from(u8::try_from(err.exit_code()).unwrap_or(1));
        }
    };
    init_logging(args.log_level);

    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("rediff: {err}");
            ExitCode::from(err.exit_code())
        }
    }
}

/// Config (§6) → repo root → cached split (key: raw diff + config) → one
/// of the two output modes (§4). `--clean` short-circuits everything: it
/// purges the cache and exits — no repo, no config, no diff needed.
fn run(args: &args::Args) -> Result<(), CliError> {
    if args.clean {
        return cache::clean();
    }

    let mut config = config::load()?;
    config.no_lsp = args.no_lsp;
    let repo = repo_root()?;
    // clap requires a ref whenever `--clean` is absent — and that is the
    // only path returning before this point.
    let reference = args
        .reference
        .clone()
        .expect("clap guarantees a ref unless --clean, which returned above");
    let source = DiffSource::Ref(reference);
    let runtime = tokio::runtime::Runtime::new()?;

    let stack = if args.no_cache {
        // --no-cache: no key, no lookup, no store — straight to the split.
        tracing::info!("cache disabled — running the split");
        runtime.block_on(split_diffs(config, source, &repo))?
    } else {
        // The key is computed from the raw diff, so the fetch runs even on a
        // cache hit — milliseconds against the analysis it can skip. (On a miss
        // it runs twice: once here for the key, once inside `split_diffs`.)
        let raw = runtime.block_on(fetch_diff(&repo, &source))?;
        let key = cache::key(&raw, &config);
        if let Some(chunks) = cache::load(&key) {
            tracing::info!("cache hit — {} chunks", chunks.len());
            chunks
        } else {
            tracing::info!("cache miss — running the split");
            let stack = runtime.block_on(split_diffs(config, source, &repo))?;
            cache::store(&key, &stack);
            stack
        }
    };

    // Interactive review is the default; --output-dir is the scripting
    // mode (§4). The pager is decided once for the loop: --git-diff pins
    // git's viewer even when difftastic is on PATH.
    args.output_dir.as_deref().map_or_else(
        || {
            let pager = if args.git_diff {
                Pager::Git
            } else {
                Pager::detect()
            };
            review::run(&repo, &stack, pager)
        },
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
/// output like usage). `--log-level` wins when given; otherwise `RUST_LOG`
/// selects the filter; otherwise rediff's own progress runs at `info`
/// while third-party crates stay quiet at `warn`.
fn init_logging(level: Option<LevelFilter>) {
    let filter = match level {
        // `off` silences everything; any other level keeps third-party
        // crates at warn and runs rediff's own logs at the chosen level.
        Some(LevelFilter::OFF) => tracing_subscriber::EnvFilter::new("off"),
        Some(level) => {
            tracing_subscriber::EnvFilter::new(format!("warn,rediff={level},rediff_core={level}"))
        }
        None => tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            tracing_subscriber::EnvFilter::new("warn,rediff=info,rediff_core=info")
        }),
    };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .init();
}
