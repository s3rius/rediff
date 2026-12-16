//! The core entry point (PLAN.md §3).

use std::path::Path;

use crate::config::RediffConfig;
use crate::error::RediffError;
use crate::{analysis, gate, git, llm, parse, routing, summary};
use crate::model::{DiffChunk, DiffSource};

/// Splits the diff described by `source` into an ordered stack of reviewable
/// chunks. The returned `Vec` is the stack order: chunk N builds on the
/// prior chunks.
///
/// Pipeline (§7): fetch & parse → token gate → supported/unsupported routing
/// → LSP components → per-hunk summaries → one LLM pass → validate & finalize.
pub async fn split_diffs(
    config: RediffConfig,
    source: DiffSource,
    repo: &Path,
) -> Result<Vec<DiffChunk>, RediffError> {
    // §7 step 1 (fetch): the raw diff — tracked changes plus synthesized
    // untracked-file additions.
    let raw_diff = git::fetch_diff(repo, &source).await?;
    // §7 step 2: the token gate — fail before expensive analysis on a
    // hopeless diff.
    gate::check_token_gate(config.diffs.max_tokens, &raw_diff)?;
    // §7 step 1 (parse): hunks with file/line info, verbatim text preserved.
    let parsed = parse::parse_diff(&raw_diff)?;
    // §7 step 3: route files into the analysis flow and the mechanical
    // `Non-code changes` bucket.
    let routes = routing::route_files(&config, &parsed, repo);
    // §7 steps 3–4: structural analysis — language servers resolve hunks,
    // the dependency graph's connected components become candidates.
    let analysis_result = analysis::analyze(&config, &parsed, &routes, repo).await?;
    // §7 step 5: per-hunk summaries — the compact structural blocks (§9
    // input) the LLM pass will group; the LLM never sees raw diffs.
    let summaries = summary::summarize(&analysis_result);
    // §7 step 6: one targeted LLM pass — structured chunk assignments out,
    // under the §11 retry policy.
    let mut client = llm::rig::RigClient::new(&config.llm);
    let assignments = llm::assign(&summaries, &mut client).await?;
    let _ = (parsed, routes, assignments);
    todo!("chunk finalization is not implemented yet — see PLAN.md §16 roadmap")
}

#[cfg(test)]
mod tests {
    use std::process::Command as StdCommand;

    use tempfile::TempDir;

    use super::*;
    use crate::config::{ApiType, DiffsConfig, LlmConfig, LspConfig, Reasoning};

    fn config(max_tokens: Option<usize>) -> RediffConfig {
        RediffConfig {
            llm: LlmConfig {
                api_type: ApiType::OpenAi,
                base_url: "https://example.com".to_owned(),
                reasoning: Reasoning::Medium,
                api_key: "test".to_owned(),
                model: "test-model".to_owned(),
            },
            diffs: DiffsConfig { max_tokens },
            lsp: vec![],
        }
    }

    /// Isolated `git` invocation for test setup (see the git module's tests).
    fn git(dir: &std::path::Path, args: &[&str]) {
        let status = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .status()
            .expect("git is installed");
        assert!(status.success(), "`git {args:?}` failed in {}", dir.display());
    }

    /// A minimal repo: one committed file, ready for worktree changes.
    fn repo_with_commit() -> TempDir {
        let dir = TempDir::new().expect("temp dir");
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.email", "test@example.com"]);
        git(dir.path(), &["config", "user.name", "Test"]);
        std::fs::write(dir.path().join("f.txt"), "before\n").expect("write");
        git(dir.path(), &["add", "-A"]);
        git(
            dir.path(),
            &["-c", "commit.gpgsign=false", "commit", "-qm", "base"],
        );
        dir
    }

    #[tokio::test]
    async fn split_diffs_propagates_fetch_errors() {
        let dir = TempDir::new().expect("temp dir");
        // Not even a git repo — the fetch stage must surface that as a Git
        // error (before the gate and parse stages are reached).
        let err = split_diffs(config(None), DiffSource::Ref("HEAD".to_owned()), dir.path())
            .await
            .expect_err("fetch fails outside a repo");
        assert!(matches!(err, RediffError::Git(_)), "{err:?}");
    }

    #[tokio::test]
    async fn split_diffs_enforces_the_token_gate() {
        let dir = repo_with_commit();
        std::fs::write(dir.path().join("f.txt"), "after and longer now\n").expect("rewrite");

        // Limit of 1 token; any real diff exceeds it. Proves the gate runs
        // after fetch (repo must be valid) and before the chunking seam.
        let err = split_diffs(config(Some(1)), DiffSource::Ref("HEAD".to_owned()), dir.path())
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
    #[should_panic(expected = "chunk finalization")]
    async fn split_diffs_stops_at_the_finalization_seam() {
        let dir = repo_with_commit();
        std::fs::write(dir.path().join("f.txt"), "after\n").expect("rewrite");

        // Fetch, gate, parse, routing, the (server-free) analysis, summaries
        // and the (call-skipping) LLM pass all succeed; the pipeline stops
        // at the finalization seam.
        let _ = split_diffs(config(None), DiffSource::Ref("HEAD".to_owned()), dir.path()).await;
    }

    #[tokio::test]
    #[should_panic(expected = "chunk finalization")]
    async fn mechanical_only_diffs_never_spawn_a_server() {
        let dir = repo_with_commit();
        std::fs::write(dir.path().join("f.txt"), "after and longer now\n").expect("rewrite");

        // A rust server is configured, but the diff only touches a
        // filetype-less file — everything routes mechanical, so no server
        // may spawn (this test must stay live-free per §13).
        let mut lsp_config = config(None);
        lsp_config.lsp = vec![LspConfig {
            cmd: vec!["rust-analyzer".to_string()],
            filetypes: vec!["rust".to_string()],
            root_markers: vec!["Cargo.toml".to_string()],
        }];

        let _ = split_diffs(lsp_config, DiffSource::Ref("HEAD".to_owned()), dir.path()).await;
    }
}