//! `rediff` — the command-line front end.
//!
//! One non-interactive run per invocation: split the diff between `<from>`
//! and `<to>` into reviewable chunks with the LLM, then write them as
//! `N-<title>.diff` files into the output directory. The split runs in a
//! detached worktree under the temp directory — the user's checkout is
//! never disturbed — and the worktree is removed when the run ends,
//! whatever the outcome.
//! Exit codes: 0 success, 1 runtime failure, 2 usage (clap's).
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

mod args;
mod config;
mod error;
mod output;
mod xdg;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use rediff_core::{
    Splitter, git,
    observer::{SplitEvent, SplitObserver},
};

use crate::error::CliError;

/// Groupings that fail validation are retried this many times before the
/// core repairs them mechanically — the desktop's value, mirrored here.
const MAX_SPLIT_ATTEMPTS: usize = 3;

/// The base ref a run diffs from when `<from>` is not given.
const DEFAULT_FROM: &str = "HEAD";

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
    init_logging();

    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("rediff: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Config → repo root → the run's worktree → the split → the output
/// files. The working directory picks the repository; relative paths —
/// `--output` included — resolve against it.
fn run(args: &args::Args) -> Result<(), CliError> {
    let cwd = std::env::current_dir()?;
    run_in(&cwd, args)
}

/// The whole run against `cwd` — split out from [`run`] so the tests can
/// drive it on a fixture repository without touching the process-wide
/// working directory.
fn run_in(cwd: &Path, args: &args::Args) -> Result<(), CliError> {
    let config = config::load(args.config.as_deref())?;
    // The working directory picks the repository: an invocation from a
    // subdirectory resolves to the top level first.
    let repo = git::repo_root(cwd)?;
    // Without `<from>`, the current HEAD is the base of the diff. It
    // resolves against the user's checkout, not the run's worktree:
    // inside the worktree HEAD would name the `to` materialization.
    let from_ref = args.from.as_deref().unwrap_or(DEFAULT_FROM);
    let from = git::resolve_ref(&repo, from_ref)?;
    // The run's workspace: the `to` ref materialized detached under the
    // temp directory. The split — and every language server it starts —
    // reads that tree, never the user's checkout. The guard removes it
    // when dropped: every exit path, success or failure.
    let workspace = Workspace::create(&repo, &args.to)?;

    let runtime = tokio::runtime::Runtime::new()?;
    let observer = ProgressObserver;
    let chunks = runtime.block_on(async {
        // The LLM client rides inside the splitter; construction is
        // offline. The comment, when given, steers the grouping prompt.
        // The worktree holds the reviewed tree, but the language
        // servers resolve the project's dependencies from the
        // checkout's virtualenv — the worktree never carries one.
        let mut splitter = Splitter::new(&workspace.path, config).with_checkout(repo.clone());
        let result = splitter
            .split(
                Some(from.as_str()),
                &args.to,
                MAX_SPLIT_ATTEMPTS,
                args.comment.as_deref(),
                None,
                Some(&observer),
            )
            .await;
        // Stop every server the split started — the worktree goes next.
        splitter.lsp().shutdown().await;
        result
    })?;

    let output = if args.output.is_relative() {
        cwd.join(&args.output)
    } else {
        args.output.clone()
    };
    output::write_chunks(&output, &chunks)
}

/// The run's workspace: a detached worktree under the temp directory
/// materializing the `to` ref, rooted at by the splitter and every
/// language server it starts. Removed on drop — the run owns the
/// directory outright, success or failure.
struct Workspace {
    repo: PathBuf,
    path: PathBuf,
}

impl Workspace {
    fn create(repo: &Path, rev: &str) -> Result<Self, CliError> {
        let path = git::worktree_add_detached(repo, rev)?;
        Ok(Self {
            repo: repo.to_path_buf(),
            path,
        })
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if let Err(err) = git::worktree_remove(&self.repo, &self.path) {
            tracing::warn!("could not remove worktree `{}`: {err}", self.path.display());
        }
    }
}

/// The split's progress to the log: every stage the core reports becomes
/// one line on stderr — a non-interactive run has no other window.
/// Per-file progress sits at debug: a large diff would drown the stages.
struct ProgressObserver;

impl SplitObserver for ProgressObserver {
    fn on_event(&self, event: &SplitEvent) {
        match event {
            SplitEvent::UpdatingWorktree => {
                tracing::info!("moving the review tree to the reviewed tip...");
            }
            SplitEvent::GettingDiff => tracing::info!("fetching the diff..."),
            SplitEvent::ParsingDiff => tracing::info!("parsing the diff..."),
            SplitEvent::LSPServerStarted { server, .. } => {
                tracing::info!("LSP server `{server}` started");
            }
            SplitEvent::LSPWaiting { server } => {
                tracing::info!("waiting for LSP server `{server}` to be ready...");
            }
            SplitEvent::GettingLSPReferences {
                current,
                processed,
                total,
            } => {
                tracing::debug!("enriching hunks: {processed}/{total} files ({current})");
            }
            SplitEvent::PromptingModel => {
                tracing::info!("asking the model to group the hunks...");
            }
            SplitEvent::SplitRejected { reason } => {
                tracing::warn!("grouping rejected, revising:\n{reason}");
            }
            SplitEvent::Completed => tracing::info!("split complete"),
        }
    }
}

/// Install the log subscriber: logs go to stderr (stdout stays for
/// program output). `RUST_LOG` selects the filter; otherwise rediff's own
/// progress runs at `info` while third-party crates stay quiet at `warn`.
fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new("warn,rediff=info,rediff_core=info")
    });
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .init();
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use rediff_core::RediffError;

    use super::*;
    use crate::args;

    /// A fixture git invocation runs with empty global and system config:
    /// host settings must never leak into a test repo.
    fn git(repo: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A repository whose `main` holds an executable-bit change on
    /// `feature`: the diff has no hunks at all, so the split stays
    /// mechanical and the tests never reach a model. The config stands at
    /// an unreachable LLM for the same reason. Returns the repo, the
    /// config directory, and an output directory.
    fn mechanical_fixture() -> (tempfile::TempDir, tempfile::TempDir, tempfile::TempDir) {
        let repo = tempfile::tempdir().expect("tempdir");
        git(repo.path(), &["init", "-q", "-b", "main"]);
        git(repo.path(), &["config", "user.email", "test@example.com"]);
        git(repo.path(), &["config", "user.name", "Test"]);
        std::fs::write(repo.path().join("script.sh"), "#!/bin/sh\n").expect("write");
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-qm", "script"]);
        git(repo.path(), &["switch", "-qc", "feature"]);
        // A mode-only change: the diff carries `old/new mode` lines and no
        // hunks.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                repo.path().join("script.sh"),
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("chmod");
        }
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-qm", "chmod"]);
        // Back on `main`: `rediff feature` now diffs HEAD against the
        // branch — the mode change in the forward direction.
        git(repo.path(), &["switch", "-q", "main"]);

        let (config, output) = unreachable_llm_and_output_dir();
        (repo, config, output)
    }

    /// A repository whose `feature` branch edits a line of `a.txt`: the
    /// diff carries real hunks, so the split reaches the (unreachable)
    /// model and fails — the failure path a mechanical diff never takes.
    fn hunk_fixture() -> (tempfile::TempDir, tempfile::TempDir, tempfile::TempDir) {
        let repo = tempfile::tempdir().expect("tempdir");
        git(repo.path(), &["init", "-q", "-b", "main"]);
        git(repo.path(), &["config", "user.email", "test@example.com"]);
        git(repo.path(), &["config", "user.name", "Test"]);
        std::fs::write(repo.path().join("a.txt"), "one\n").expect("write");
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-qm", "base"]);
        git(repo.path(), &["switch", "-qc", "feature"]);
        std::fs::write(repo.path().join("a.txt"), "two\n").expect("write");
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-qm", "edit"]);
        git(repo.path(), &["switch", "-q", "main"]);

        let (config, output) = unreachable_llm_and_output_dir();
        (repo, config, output)
    }

    /// The config directory (an unreachable LLM — construction is
    /// offline, the first call is what fails) and output directory both
    /// fixtures share.
    fn unreachable_llm_and_output_dir() -> (tempfile::TempDir, tempfile::TempDir) {
        let config = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            config.path().join("config.toml"),
            r#"
            [llm]
            api_type = "openai"
            base_url = "http://127.0.0.1:9/v1"
            reasoning = "low"
            api_key = "test-key"
            model = "test-model"
            "#,
        )
        .expect("write config");

        let output = tempfile::tempdir().expect("tempdir");
        (config, output)
    }

    fn fixture_args(config: &Path, output: &Path, comment: Option<&str>) -> args::Args {
        args::Args {
            config: Some(config.to_path_buf()),
            output: output.to_path_buf(),
            comment: comment.map(str::to_owned),
            to: "feature".to_owned(),
            from: None,
        }
    }

    /// The worktrees `repo` has registered: its main workspace plus any
    /// leftovers of the run under test.
    fn worktree_count(repo: &Path) -> usize {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .expect("git runs");
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count()
    }

    #[test]
    fn a_mechanical_run_writes_diffs_and_cleans_up() {
        let (repo, config, output) = mechanical_fixture();

        run_in(
            repo.path(),
            &fixture_args(config.path(), output.path(), None),
        )
        .expect("run");

        // The mode change landed as one numbered chunk.
        let written: Vec<String> = std::fs::read_dir(output.path())
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(written, ["0-non-code-changes.diff"], "{written:?}");
        let diff =
            std::fs::read_to_string(output.path().join("0-non-code-changes.diff")).expect("read");
        assert!(diff.contains("old mode 100644"), "{diff}");
        assert!(diff.contains("new mode 100755"), "{diff}");

        // The workspace is gone and the user's checkout stands as it was.
        assert_eq!(worktree_count(repo.path()), 1);
        let head = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["symbolic-ref", "--short", "HEAD"])
            .output()
            .expect("git runs");
        assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "main");
    }

    #[test]
    fn a_comment_still_runs_the_mechanical_split() {
        // The comment rides the prompt's seam; a mechanical diff never
        // reaches a model, so the run succeeds exactly as without one.
        let (repo, config, output) = mechanical_fixture();

        run_in(
            repo.path(),
            &fixture_args(config.path(), output.path(), Some("be brief")),
        )
        .expect("run");

        assert!(output.path().join("0-non-code-changes.diff").is_file());
        assert_eq!(worktree_count(repo.path()), 1);
    }

    #[test]
    fn an_unknown_base_ref_fails_before_any_workspace() {
        let (repo, config, output) = mechanical_fixture();
        let mut args = fixture_args(config.path(), output.path(), None);
        args.from = Some("no-such-ref".to_owned());

        // The base resolves against the main repo before the worktree
        // exists: a bad ref fails without leaving anything behind.
        let err = run_in(repo.path(), &args).expect_err("unknown ref");
        assert!(
            matches!(err, CliError::Core(RediffError::Git(_))),
            "got {err}"
        );
        assert_eq!(worktree_count(repo.path()), 1);
    }

    #[test]
    fn a_failed_split_still_removes_the_workspace() {
        let (repo, config, output) = hunk_fixture();

        // The model is unreachable: the split fails after the workspace
        // stood — the run must still take it down.
        let err = run_in(
            repo.path(),
            &fixture_args(config.path(), output.path(), None),
        )
        .expect_err("unreachable model");
        assert!(matches!(err, CliError::Core(_)), "got {err}");
        assert_eq!(worktree_count(repo.path()), 1);
        assert_eq!(std::fs::read_dir(output.path()).expect("read").count(), 0);
    }

    #[test]
    fn the_workspace_is_removed_when_dropped() {
        let (repo, _config, _output) = mechanical_fixture();

        let workspace = Workspace::create(repo.path(), "main").expect("workspace");
        let path = workspace.path.clone();
        assert_eq!(worktree_count(repo.path()), 2);

        drop(workspace);

        assert!(!path.exists());
        assert_eq!(worktree_count(repo.path()), 1);
    }
}
