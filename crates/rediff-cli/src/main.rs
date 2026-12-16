//! `rediff` — CLI presentation layer.
//!
//! The whole file is frontend wiring: argument parsing, config loading, the
//! [`Splitter`](rediff_core::Splitter) session, and one of the two output
//! modes — the interactive review loop (ratatui picker + difft/git viewer)
//! or `--output-dir`.
//! Exit codes: 0 success, 1 runtime failure, 2 usage, 3 diff too large.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

mod args;
mod cache;
mod config;
mod error;
mod filter;
mod output;
mod pager;
mod review;
mod sections;
mod xdg;

use std::process::ExitCode;

use clap::Parser;

use rediff_core::{DiffChunk, RigClient, Splitter, fetch_diff, repo_root};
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

/// Config → repo root → cached split (key: raw diff + config) → one of the
/// two output modes. `--clean` short-circuits everything: it purges the
/// cache and exits — no repo, no config, no diff needed.
fn run(args: &args::Args) -> Result<(), CliError> {
    if args.clean {
        return cache::clean();
    }

    let mut config = config::load()?;
    config.no_lsp = args.no_lsp;
    let runtime = tokio::runtime::Runtime::new()?;
    // Diff paths are repo-root-relative and routing walks root markers up
    // to the root: an invocation from a subdirectory resolves to the top
    // level first.
    let cwd = std::env::current_dir()?;
    let repo = runtime.block_on(repo_root(&cwd))?;
    // clap requires a ref whenever `--clean` is absent — and that is the
    // only path returning before this point.
    let reference = args
        .reference
        .as_deref()
        .expect("clap requires a reference outside --clean");
    // The LLM client rides through the core's seam: rig is the real
    // implementation, and construction is offline.
    let client = RigClient::new(&config.llm);

    // The key is computed from the raw diff, so the fetch runs even on a
    // cache hit — milliseconds against the analysis it can skip. The
    // same fetch feeds the split on a miss: one `git diff` per run.
    let raw = runtime.block_on(fetch_diff(&repo, reference))?;
    let key = cache::key(&raw, &config);

    // One splitting session for the run: the conversation with the LLM
    // lives in it, so every comment is the next turn — the model corrects
    // its own grouping instead of starting from scratch. A cache hit
    // resumes the session from the cached analysis and stack: no language
    // server spawns, and the conversation is seeded with the grouping the
    // reviewer already saw.
    let mut splitter = Splitter::new(config, repo.clone(), client);
    let mut stack = if let Some(cached) = cache::load(&key) {
        tracing::info!("cache hit — {} chunks", cached.chunks.len());
        runtime.block_on(splitter.resume(&raw, cached.analysis, &cached.chunks))?;
        cached.chunks
    } else {
        tracing::info!("cache miss — running the split");
        let split = runtime.block_on(splitter.split(&raw))?;
        cache::store(&key, &split.stack, &split.analysis);
        split.stack
    };

    // The re-prompt seam the review loop drives: the comment in, the fresh
    // stack out. The re-prompted split replaces the cached entry — the
    // comment stays out of the key; LLM groupings are non-deterministic
    // anyway, and the latest split is the one the reviewer last saw.
    let reprompt = |comment: &str| -> Result<Vec<DiffChunk>, CliError> {
        let split = runtime.block_on(splitter.comment(comment))?;
        cache::store(&key, &split.stack, &split.analysis);
        Ok(split.stack)
    };

    // Interactive review is the default; --output-dir is the scripting
    // mode. The pager is decided once for the loop: --git-diff pins
    // git's viewer even when difftastic is on PATH.
    if let Some(dir) = args.output_dir.as_deref() {
        output::write_chunks(dir, &stack)
    } else {
        let pager = if args.git_diff {
            Pager::Git
        } else {
            Pager::detect()
        };
        review::run(&repo, &mut stack, pager, reprompt)
    }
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
