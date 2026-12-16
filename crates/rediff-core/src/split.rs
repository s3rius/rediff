//! The core entry points (PLAN.md §3).

use std::path::Path;
use std::time::Instant;

use crate::config::RediffConfig;
use crate::error::RediffError;
use crate::llm::LlmClient;
use crate::model::{DiffChunk, DiffSource};
use crate::{analysis, finalize, gate, git, llm, parse, routing, summary};

/// Splits the diff described by `source` into an ordered stack of reviewable
/// chunks.
///
/// Fetches the raw text with the git module's `fetch_diff`, then runs
/// [`split_raw`]. Callers that already hold the raw diff (the CLI keys its
/// cache under the diff's digest) call [`split_raw`] directly, so the fetch
/// runs only once.
///
/// The returned `Vec` is the stack order: chunk N builds on the prior chunks.
pub async fn split_diffs<C>(
    config: RediffConfig,
    source: DiffSource,
    repo: &Path,
    client: &mut C,
) -> Result<Vec<DiffChunk>, RediffError>
where
    C: LlmClient + ?Sized,
{
    // §7 step 1 (fetch): the raw diff — tracked changes plus synthesized
    // untracked-file additions.
    let raw_diff = git::fetch_diff(repo, &source).await?;
    split_raw(config, &raw_diff, repo, client).await
}

/// Splits an already-fetched raw diff into an ordered stack of reviewable
/// chunks (§7 steps 2–7): token gate → parse → routing → LSP components →
/// per-hunk summaries → one LLM pass → validate & finalize.
///
/// `client` drives the LLM pass through the [`LlmClient`] seam (§13). The
/// returned `Vec` is the stack order: chunk N builds on the prior chunks.
/// Stage costs land in the log (debug per stage, info for the total).
pub async fn split_raw<C>(
    config: RediffConfig,
    raw_diff: &str,
    repo: &Path,
    client: &mut C,
) -> Result<Vec<DiffChunk>, RediffError>
where
    C: LlmClient + ?Sized,
{
    let started = Instant::now();
    // §7 step 2: the token gate — fail before expensive analysis on a
    // hopeless diff.
    gate::check_token_gate(config.diffs.max_tokens, raw_diff)?;
    // §7 step 1 (parse): hunks with file/line info, verbatim text preserved.
    let parsed = parse::parse_diff(raw_diff)?;
    // §7 step 3: route files into the analysis flow and the mechanical
    // `Non-code changes` bucket.
    let routes = routing::route_files(&config, &parsed, repo).await;
    let analyzed = routes
        .iter()
        .filter(|route| route.enters_candidate_flow())
        .count();
    tracing::info!(
        files = parsed.files.len(),
        hunks = parsed
            .files
            .iter()
            .map(|file| file.hunks.len())
            .sum::<usize>(),
        analyzed,
        mechanical = routes.len() - analyzed,
        "parsed and routed the diff"
    );
    tracing::debug!(
        stage = "fetch/gate/parse/routing",
        ms = started.elapsed().as_millis()
    );

    // §7 steps 3–4: structural analysis — language servers resolve hunks,
    // the dependency graph's connected components become candidates.
    let stage = Instant::now();
    let analysis_result = analysis::analyze(&config, &parsed, &routes, repo).await?;
    tracing::debug!(stage = "analysis", ms = stage.elapsed().as_millis());

    // §7 step 5: per-hunk summaries — the compact structural blocks (§9
    // input) the LLM pass will group; the LLM never sees raw diffs.
    // §7 step 6: one targeted LLM pass — structured chunk assignments out,
    // under the §11 retry policy.
    let stage = Instant::now();
    let summaries = summary::summarize(&analysis_result);
    tracing::info!(
        candidates = summaries.len(),
        "asking the LLM to group the changes"
    );
    let assignments = llm::assign(&summaries, &mut *client).await?;
    tracing::info!(chunks = assignments.chunks.len(), "the LLM answered");
    tracing::debug!(stage = "llm", ms = stage.elapsed().as_millis());

    // §7 step 7: validate & finalize — coverage enforcement (re-prompt
    // once, then deterministic fallback), one chance to split coarse
    // groupings, cycle merge, topological sort, reconstructed diffs,
    // mechanical chunk last.
    let stage = Instant::now();
    let universe = finalize::Universe::new(&analysis_result);
    let assignments =
        finalize::ensure_coverage(assignments, &universe, &summaries, &mut *client).await?;
    let assignments =
        finalize::ensure_reviewable(assignments, &universe, &summaries, &mut *client).await?;
    let stack = finalize::build_stack(&assignments, &analysis_result, &parsed, &routes);
    tracing::debug!(stage = "finalize", ms = stage.elapsed().as_millis());

    tracing::info!(
        chunks = stack.len(),
        ms = started.elapsed().as_millis(),
        "split done"
    );
    Ok(stack)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::config::{LspConfig, RediffConfig};
    use crate::llm::{LlmChunking, LlmError};
    use crate::testutil::{config as base_config, git};

    /// Every pipeline test here runs a mechanical-only diff: the LLM pass
    /// must never be reached, so any call is a test failure.
    struct UnusedLlm;

    // The mock body is synchronous by design; the trait shape dictates
    // `async`.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    impl LlmClient for UnusedLlm {
        async fn complete(&mut self, _prompt: &str) -> Result<LlmChunking, LlmError> {
            panic!("a mechanical-only diff must never reach the LLM");
        }
    }

    fn config(max_tokens: Option<usize>) -> RediffConfig {
        let mut config = base_config();
        config.diffs.max_tokens = max_tokens;
        config
    }

    /// A minimal repo: one committed file, ready for worktree changes.
    fn repo_with_commit() -> TempDir {
        let dir = TempDir::new().expect("temp dir");
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.email", "test@example.com"]);
        git(dir.path(), &["config", "user.name", "Test"]);
        std::fs::write(dir.path().join("f.txt"), "before\n").expect("write");
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "base"]);
        dir
    }

    #[tokio::test]
    async fn split_diffs_propagates_fetch_errors() {
        let dir = TempDir::new().expect("temp dir");
        // Not even a git repo — the fetch stage must surface that as a Git
        // error (before the gate and parse stages are reached).
        let err = split_diffs(
            config(None),
            DiffSource::Ref("HEAD".to_owned()),
            dir.path(),
            &mut UnusedLlm,
        )
        .await
        .expect_err("fetch fails outside a repo");
        assert!(matches!(err, RediffError::Git(_)), "{err:?}");
    }

    #[tokio::test]
    async fn split_raw_of_an_empty_diff_returns_an_empty_stack() {
        let dir = TempDir::new().expect("temp dir");
        // Nothing to parse, nothing to route, no candidates: the pipeline
        // runs end to end and the stack comes back empty.
        let stack = split_raw(config(None), "", dir.path(), &mut UnusedLlm)
            .await
            .expect("empty diff splits");
        assert_eq!(stack, Vec::<DiffChunk>::new());
    }

    #[tokio::test]
    async fn split_diffs_enforces_the_token_gate() {
        let dir = repo_with_commit();
        std::fs::write(dir.path().join("f.txt"), "after and longer now\n").expect("rewrite");

        // Limit of 1 token; any real diff exceeds it. Proves the gate runs
        // after fetch (repo must be valid) and before the chunking seam.
        let err = split_diffs(
            config(Some(1)),
            DiffSource::Ref("HEAD".to_owned()),
            dir.path(),
            &mut UnusedLlm,
        )
        .await
        .expect_err("gate must fire");
        match err {
            RediffError::TooLarge { got, limit } => {
                assert_eq!(limit, 1);
                assert!(got > 1, "estimate must exceed the limit, got {got}");
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn split_diffs_returns_the_stack_for_a_mechanical_diff() {
        let dir = repo_with_commit();
        std::fs::write(dir.path().join("f.txt"), "after\n").expect("rewrite");

        // The whole pipeline runs: fetch, gate, parse, routing (mechanical
        // only), the server-free analysis, empty summaries — so the LLM
        // pass skips the call — and finalization emits the single mechanical
        // chunk.
        let stack = split_diffs(
            config(None),
            DiffSource::Ref("HEAD".to_owned()),
            dir.path(),
            &mut UnusedLlm,
        )
        .await
        .expect("pipeline completes");
        assert_eq!(stack.len(), 1);
        assert_eq!(stack[0].title, "Non-code changes");
        assert!(stack[0].diff.contains("f.txt"), "{}", stack[0].diff);
    }

    #[tokio::test]
    async fn mechanical_only_diffs_never_spawn_a_server() {
        let dir = repo_with_commit();
        std::fs::write(dir.path().join("f.txt"), "after and longer now\n").expect("rewrite");

        // A rust server is configured, but the diff only touches a
        // filetype-less file — everything routes mechanical, so no server
        // may spawn (this test must stay live-free per §13).
        let mut lsp_config = config(None);
        lsp_config.lsp = vec![LspConfig {
            cmd: vec!["rust-analyzer".to_string()],
            filetypes: vec!["rs".to_string()],
            root_markers: vec!["Cargo.toml".to_string()],
        }];

        let stack = split_diffs(
            lsp_config,
            DiffSource::Ref("HEAD".to_owned()),
            dir.path(),
            &mut UnusedLlm,
        )
        .await
        .expect("pipeline completes without a server");
        assert_eq!(stack.len(), 1);
        assert_eq!(stack[0].title, "Non-code changes");
    }
}
