//! The core entry point (PLAN.md §3).

use std::path::Path;

use crate::config::RediffConfig;
use crate::error::RediffError;
use crate::git;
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
    // untracked-file additions — is fetched for real. Everything after this
    // seam lands with later roadmap steps (§16).
    let raw_diff = git::fetch_diff(repo, &source).await?;
    let _ = (config, raw_diff);
    todo!("chunking pipeline is not implemented yet — see PLAN.md §16 roadmap")
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::config::{ApiType, DiffsConfig, LlmConfig, Reasoning};

    fn config() -> RediffConfig {
        RediffConfig {
            llm: LlmConfig {
                api_type: ApiType::OpenAi,
                base_url: "https://example.com".to_owned(),
                reasoning: Reasoning::Medium,
                api_key: "test".to_owned(),
                model: "test-model".to_owned(),
            },
            diffs: DiffsConfig { max_tokens: None },
            lsp: vec![],
        }
    }

    #[tokio::test]
    async fn split_diffs_propagates_fetch_errors() {
        let dir = TempDir::new().expect("temp dir");
        // Not even a git repo — the fetch stage must surface that as a Git
        // error (before the chunking seam is reached).
        let err = split_diffs(config(), DiffSource::Ref("HEAD".to_owned()), dir.path())
            .await
            .expect_err("fetch fails outside a repo");
        assert!(matches!(err, RediffError::Git(_)), "{err:?}");
    }
}