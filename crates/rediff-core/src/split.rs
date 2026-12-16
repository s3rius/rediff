//! The core entry point: the [`Splitter`] — one splitting session per diff.
//!
//! The splitter holds the session's state: the diff-derived structures
//! (parsed diff, routes, analysis, summaries) and the conversation with the
//! LLM. [`split`](Splitter::split) runs the whole pipeline; every
//! reviewer comment is the next turn of the *same* conversation
//! ([`comment`](Splitter::comment)), so the model corrects its own grouping
//! instead of starting from scratch. [`resume`](Splitter::resume) rebuilds
//! a session from cached results — the conversation is seeded with the
//! grouping the reviewer already saw.

use std::path::PathBuf;
use std::time::Instant;

use crate::analysis::Analysis;
use crate::config::RediffConfig;
use crate::error::RediffError;
use crate::llm::{self, LlmClient, Message};
use crate::model::DiffChunk;
use crate::parse::ParsedDiff;
use crate::routing::FileRoute;
use crate::{analysis, finalize, gate, parse, routing, summary};

/// What a split run produces: the reviewable stack, plus the analysis it
/// came from — the CLI caches the analysis beside the stack so a resumed
/// session skips the language servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Split {
    /// The stack order: chunk N builds on the prior chunks.
    pub stack: Vec<DiffChunk>,
    /// The structural analysis behind the stack.
    pub analysis: Analysis,
}

/// The diff-derived state a session carries: everything the stack build and
/// the summaries need, computed once and reused by every comment turn.
struct Prepared {
    parsed: ParsedDiff,
    routes: Vec<FileRoute>,
    analysis: Analysis,
    summaries: Vec<String>,
}

/// One splitting session: the config, the repo, the LLM client, the
/// conversation, and the prepared diff state.
///
/// Lifecycle: [`new`](Splitter::new) then either
/// [`split`](Splitter::split) (the first pass — full pipeline, servers
/// included) or [`resume`](Splitter::resume) (a cached session — the
/// conversation is seeded, no servers). After either, every
/// [`comment`](Splitter::comment) is one more turn of the conversation.
pub struct Splitter<C: LlmClient> {
    config: RediffConfig,
    repo: PathBuf,
    client: C,
    /// The conversation with the LLM: the summaries turn, the grouping
    /// answers, the reviewer comments — each re-prompt a turn, never a
    /// rebuild.
    conversation: Vec<Message>,
    /// The prepared state, set by `split`/`resume`: `None` until the diff
    /// has been through the pipeline.
    prepared: Option<Prepared>,
}

impl<C: LlmClient> Splitter<C> {
    /// A session over `repo` with `config` and `client`: no diff yet.
    pub const fn new(config: RediffConfig, repo: PathBuf, client: C) -> Self {
        Self {
            config,
            repo,
            client,
            conversation: Vec::new(),
            prepared: None,
        }
    }

    /// The first split: token gate → parse → routing → LSP components →
    /// per-hunk summaries → the conversation's opening turn → validate &
    /// finalize.
    ///
    /// The CLI fetches the raw diff first (its cache key is computed from
    /// it), then calls this. Stage costs land in the log (debug per stage,
    /// info for the total). A mechanical-only diff never reaches a
    /// provider — there is nothing to group.
    pub async fn split(&mut self, raw_diff: &str) -> Result<Split, RediffError> {
        let started = Instant::now();
        gate::check_token_gate(self.config.diffs.max_tokens, raw_diff)?;
        let parsed = parse::parse_diff(raw_diff)?;
        let routes = routing::route_files(&self.config, &parsed, &self.repo).await;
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

        let stage = Instant::now();
        let analysis = analysis::analyze(&self.config, &parsed, &routes, &self.repo).await?;
        tracing::debug!(stage = "analysis", ms = stage.elapsed().as_millis());

        // The LLM never sees raw diffs — only the compact structural
        // summaries, as the conversation's opening turn.
        let stage = Instant::now();
        let summaries = summary::summarize(&analysis);
        let assignments = if summaries.is_empty() {
            tracing::info!("no candidates — the LLM pass skips the call");
            llm::LlmChunking { chunks: Vec::new() }
        } else {
            tracing::info!(
                candidates = summaries.len(),
                "asking the LLM to group the changes"
            );
            llm::ask(
                &mut self.conversation,
                llm::build_prompt(&summaries),
                &mut self.client,
            )
            .await?
        };
        tracing::info!(chunks = assignments.chunks.len(), "the LLM answered");
        tracing::debug!(stage = "llm", ms = stage.elapsed().as_millis());

        let stage = Instant::now();
        let prepared = Prepared {
            parsed,
            routes,
            analysis: analysis.clone(),
            summaries,
        };
        let stack = finalize_tail(
            assignments,
            &prepared,
            &mut self.conversation,
            &mut self.client,
        )
        .await?;
        self.prepared = Some(prepared);
        tracing::debug!(stage = "finalize", ms = stage.elapsed().as_millis());

        tracing::info!(
            chunks = stack.len(),
            ms = started.elapsed().as_millis(),
            "split done"
        );
        Ok(Split { stack, analysis })
    }

    /// Rebuild a session from cached results: the analysis of a previous
    /// run and the stack it produced. No language server spawns — the
    /// conversation is seeded with what already happened (the summaries
    /// turn, then the grouping the reviewer saw as the assistant's
    /// answer), so the first comment still rides a real context.
    ///
    /// The raw diff is re-parsed and re-routed (cheap — pure string work
    /// plus a few stat calls): the stack build needs the verbatim texts,
    /// and the cache stores neither.
    pub async fn resume(
        &mut self,
        raw_diff: &str,
        analysis: Analysis,
        previous: &[DiffChunk],
    ) -> Result<(), RediffError> {
        gate::check_token_gate(self.config.diffs.max_tokens, raw_diff)?;
        let parsed = parse::parse_diff(raw_diff)?;
        let routes = routing::route_files(&self.config, &parsed, &self.repo).await;
        let summaries = summary::summarize(&analysis);
        if !summaries.is_empty() {
            self.conversation
                .push(Message::User(llm::build_prompt(&summaries)));
            self.conversation
                .push(llm::assistant_turn(&chunking_from_stack(previous)));
        }
        self.prepared = Some(Prepared {
            parsed,
            routes,
            analysis,
            summaries,
        });
        Ok(())
    }

    /// A reviewer comment on the current split: the next turn of the same
    /// conversation. The model sees its own grouping and every earlier
    /// comment, so it corrects rather than rebuilds; coverage and
    /// review-size enforcement run over the answer as they do on the first
    /// split.
    ///
    /// A mechanical-only session (no analyzed hunks) never reaches a
    /// provider — the comment cannot change a stack the LLM never saw, and
    /// the stack comes back as-is.
    pub async fn comment(&mut self, comment: &str) -> Result<Split, RediffError> {
        let Some(prepared) = self.prepared.as_ref() else {
            return Err(RediffError::State(
                "comment() before split() or resume() — there is nothing to regroup".to_owned(),
            ));
        };
        if prepared.summaries.is_empty() {
            tracing::info!("no LLM-classified changes — the comment returns the stack as-is");
            let stack = finalize::build_stack(
                &llm::LlmChunking { chunks: Vec::new() },
                &prepared.analysis,
                &prepared.parsed,
                &prepared.routes,
            );
            return Ok(Split {
                stack,
                analysis: prepared.analysis.clone(),
            });
        }

        tracing::info!("the reviewer's comment joins the conversation");
        let assignments = llm::ask(
            &mut self.conversation,
            comment_turn(comment),
            &mut self.client,
        )
        .await?;
        tracing::info!(chunks = assignments.chunks.len(), "the LLM answered");

        let stack = finalize_tail(
            assignments,
            prepared,
            &mut self.conversation,
            &mut self.client,
        )
        .await?;
        Ok(Split {
            stack,
            analysis: prepared.analysis.clone(),
        })
    }
}

/// The tail shared by the split and the comment turns: coverage and
/// review-size enforcement (each appends a conversation turn when it
/// fires), then the stack build.
async fn finalize_tail<C: LlmClient>(
    assignments: llm::LlmChunking,
    prepared: &Prepared,
    conversation: &mut Vec<Message>,
    client: &mut C,
) -> Result<Vec<DiffChunk>, RediffError> {
    let universe = finalize::Universe::new(&prepared.analysis);
    let assignments =
        finalize::ensure_coverage(assignments, &universe, conversation, client).await?;
    let assignments =
        finalize::ensure_reviewable(assignments, &universe, conversation, client).await?;
    Ok(finalize::build_stack(
        &assignments,
        &prepared.analysis,
        &prepared.parsed,
        &prepared.routes,
    ))
}

/// The reviewer's comment as a conversation turn. Slim by design: the
/// conversation already carries the summaries, the groupings, and every
/// earlier comment — the turn only states the feedback and the invariants.
fn comment_turn(comment: &str) -> String {
    format!(
        "The reviewer commented on your grouping: \"{comment}\"\n\n\
         Regroup the hunks taking the comment into account. Every hunk id \
         must still appear in exactly one chunk, and tests stay in the same \
         chunk as the functionality they test."
    )
}

/// The grouping the reviewer already saw, back in the LLM's own format:
/// stack chunks become chunk assignments. The mechanical chunk carries no
/// hunk ids (its files never reached the LLM) and drops out.
fn chunking_from_stack(previous: &[DiffChunk]) -> llm::LlmChunking {
    llm::LlmChunking {
        chunks: previous
            .iter()
            .filter(|chunk| !chunk.hunk_ids.is_empty())
            .map(|chunk| llm::LlmChunk {
                hunks: chunk.hunk_ids.clone(),
                test_hunks: chunk.test_hunks.clone(),
                title: chunk.title.clone(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{Arc, Mutex};

    use tempfile::TempDir;

    use super::*;
    use crate::config::LspConfig;
    use crate::llm::{LlmChunk, LlmChunking, LlmError};
    use crate::testutil::{config as base_config, git};

    /// Every mechanical-only test here must never reach the LLM pass: any
    /// call is a test failure.
    struct UnusedLlm;

    // The mock body is synchronous by design; the trait shape dictates
    // `async`.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    impl LlmClient for UnusedLlm {
        async fn complete(&mut self, _messages: &[Message]) -> Result<LlmChunking, LlmError> {
            panic!("a mechanical-only diff must never reach the LLM");
        }
    }

    /// The mock's call log, shared with the test: the client moves into the
    /// splitter, the log stays behind for assertions.
    #[derive(Clone, Default)]
    struct CallLog(Arc<Mutex<Vec<Vec<Message>>>>);

    impl CallLog {
        /// Every history the mock saw, in order.
        fn calls(&self) -> Vec<Vec<Message>> {
            self.0.lock().expect("log uncontended").clone()
        }

        /// The history of the last call.
        fn last_call(&self) -> Vec<Message> {
            self.calls().pop().unwrap_or_default()
        }

        /// The new user turn of the last call: its last message.
        fn last_turn(&self) -> Option<String> {
            match self.last_call().last() {
                Some(Message::User(text)) => Some(text.clone()),
                Some(Message::Assistant(_)) | None => None,
            }
        }
    }

    /// Canned-response mock: scripted answers up front, every history
    /// recorded in the shared log.
    struct MockLlm {
        answers: VecDeque<Result<LlmChunking, LlmError>>,
        log: CallLog,
    }

    impl MockLlm {
        /// The mock plus its call log: hand the mock to the splitter, keep
        /// the log for assertions.
        fn new(answers: Vec<Result<LlmChunking, LlmError>>) -> (Self, CallLog) {
            let log = CallLog::default();
            (
                Self {
                    answers: answers.into(),
                    log: log.clone(),
                },
                log,
            )
        }
    }

    // The mock body is synchronous by design; the trait shape dictates
    // `async`.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    impl LlmClient for MockLlm {
        async fn complete(&mut self, messages: &[Message]) -> Result<LlmChunking, LlmError> {
            self.log
                .0
                .lock()
                .expect("log uncontended")
                .push(messages.to_vec());
            self.answers
                .pop_front()
                .expect("no canned answer left for the call")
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
    async fn split_of_an_empty_diff_returns_an_empty_stack() {
        let dir = TempDir::new().expect("temp dir");
        // Nothing to parse, nothing to route, no candidates: the pipeline
        // runs end to end and the stack comes back empty.
        let mut splitter = Splitter::new(config(None), dir.path().to_path_buf(), UnusedLlm);
        let split = splitter.split("").await.expect("empty diff splits");
        assert_eq!(split.stack, Vec::<DiffChunk>::new());
    }

    #[tokio::test]
    async fn the_token_gate_fires_before_anything_else() {
        let dir = TempDir::new().expect("temp dir");
        // Limit of 1 token; any real diff text exceeds it. The gate must
        // fire before parse or routing do any work.
        let raw = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n-a\n+b\n";
        let mut splitter = Splitter::new(config(Some(1)), dir.path().to_path_buf(), UnusedLlm);
        let err = splitter.split(raw).await.expect_err("gate must fire");
        match err {
            RediffError::TooLarge { got, limit } => {
                assert_eq!(limit, 1);
                assert!(got > 1, "estimate must exceed the limit, got {got}");
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_mechanical_diff_returns_the_stack() {
        let dir = repo_with_commit();
        std::fs::write(dir.path().join("f.txt"), "after\n").expect("rewrite");

        // The whole pipeline runs: gate, parse, routing (mechanical only),
        // the server-free analysis, empty summaries — so the LLM pass skips
        // the call — and finalization emits the single mechanical chunk.
        let raw = crate::git::fetch_diff(dir.path(), "HEAD")
            .await
            .expect("fetch");
        let mut splitter = Splitter::new(config(None), dir.path().to_path_buf(), UnusedLlm);
        let split = splitter.split(&raw).await.expect("pipeline completes");
        assert_eq!(split.stack.len(), 1);
        assert_eq!(split.stack[0].title, "Non-code changes");
        assert!(
            split.stack[0].diff.contains("f.txt"),
            "{}",
            split.stack[0].diff
        );
    }

    #[tokio::test]
    async fn mechanical_only_diffs_never_spawn_a_server() {
        let dir = repo_with_commit();
        std::fs::write(dir.path().join("f.txt"), "after and longer now\n").expect("rewrite");

        // A rust server is configured, but the diff only touches a
        // filetype-less file — everything routes mechanical, so no server
        // may spawn (this test must stay free of live servers).
        let mut lsp_config = config(None);
        lsp_config.lsp = vec![LspConfig {
            cmd: vec!["rust-analyzer".to_string()],
            filetypes: vec!["rs".to_string()],
            root_markers: vec!["Cargo.toml".to_string()],
            language_ids: BTreeMap::new(),
        }];

        let raw = crate::git::fetch_diff(dir.path(), "HEAD")
            .await
            .expect("fetch");
        let mut splitter = Splitter::new(lsp_config, dir.path().to_path_buf(), UnusedLlm);
        let split = splitter
            .split(&raw)
            .await
            .expect("pipeline completes without a server");
        assert_eq!(split.stack.len(), 1);
        assert_eq!(split.stack[0].title, "Non-code changes");
    }

    #[tokio::test]
    async fn a_comment_on_a_mechanical_session_never_reaches_the_llm() {
        let dir = repo_with_commit();
        std::fs::write(dir.path().join("f.txt"), "after\n").expect("rewrite");
        let raw = crate::git::fetch_diff(dir.path(), "HEAD")
            .await
            .expect("fetch");

        // The first split produces the mechanical stack without a call.
        let mut splitter = Splitter::new(config(None), dir.path().to_path_buf(), UnusedLlm);
        let split = splitter.split(&raw).await.expect("pipeline completes");

        // A resumed mechanical session: a comment cannot steer a grouping
        // the LLM never saw — UnusedLlm panics if it is ever called.
        let mut resumed = Splitter::new(config(None), dir.path().to_path_buf(), UnusedLlm);
        resumed
            .resume(&raw, split.analysis, &split.stack)
            .await
            .expect("resume");
        let commented = resumed
            .comment("split this differently")
            .await
            .expect("mechanical comment completes");
        assert_eq!(commented.stack, split.stack);
    }

    #[tokio::test]
    async fn comment_before_split_is_an_error() {
        let dir = TempDir::new().expect("temp dir");
        let mut splitter = Splitter::new(config(None), dir.path().to_path_buf(), UnusedLlm);
        let err = splitter
            .comment("regroup please")
            .await
            .expect_err("nothing to regroup yet");
        match err {
            RediffError::State(message) => assert!(message.contains("comment()"), "{message}"),
            other => panic!("expected State, got {other:?}"),
        }
    }

    /// A repo whose diff routes through the analysis flow without a live
    /// server: an `rs` LSP entry with a root marker at the repo root, and
    /// `no_lsp` so `analyze` builds standalone candidates instead of
    /// spawning. The worktree edit touches `a.rs` at two well-separated
    /// spots — two hunks for the LLM to group.
    async fn rs_repo() -> (TempDir, String) {
        let dir = repo_with_commit();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\n").expect("write");
        // Enough unchanged lines between the two edit spots that git keeps
        // the hunks apart (a gap below 2× the context merges them).
        std::fs::write(
            dir.path().join("a.rs"),
            "\
fn foo() -> u32 {
    1
}
fn pad1() -> u32 {
    10
}
fn pad2() -> u32 {
    20
}
fn pad3() -> u32 {
    30
}
fn pad4() -> u32 {
    40
}
fn bar() -> u32 {
    2
}
",
        )
        .expect("write");
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "rs"]);

        // Two insertions: `alpha` after `foo`, `omega` after `bar`.
        std::fs::write(
            dir.path().join("a.rs"),
            "\
fn foo() -> u32 {
    1
}
fn alpha() -> u32 {
    99
}
fn pad1() -> u32 {
    10
}
fn pad2() -> u32 {
    20
}
fn pad3() -> u32 {
    30
}
fn pad4() -> u32 {
    40
}
fn bar() -> u32 {
    2
}
fn omega() -> u32 {
    98
}
",
        )
        .expect("rewrite");
        let raw = crate::git::fetch_diff(dir.path(), "HEAD")
            .await
            .expect("fetch");
        (dir, raw)
    }

    fn rs_config() -> RediffConfig {
        let mut config = config(None);
        // `no_lsp`: the analyzed route exists (filetype + marker resolve),
        // but analysis builds candidates without spawning anything.
        config.no_lsp = true;
        config.lsp = vec![LspConfig {
            cmd: vec!["rust-analyzer".to_string()],
            filetypes: vec!["rs".to_string()],
            root_markers: vec!["Cargo.toml".to_string()],
            language_ids: BTreeMap::new(),
        }];
        config
    }

    fn chunking(title: &str, hunks: Vec<usize>, test_hunks: Vec<usize>) -> LlmChunking {
        LlmChunking {
            chunks: vec![LlmChunk {
                hunks,
                test_hunks,
                title: title.to_owned(),
            }],
        }
    }

    /// A coverage-clean two-chunk answer: hunks 0 and 1 apart.
    fn two_chunks() -> LlmChunking {
        LlmChunking {
            chunks: vec![
                LlmChunk {
                    hunks: vec![0],
                    test_hunks: Vec::new(),
                    title: "Foo untouched".to_owned(),
                },
                LlmChunk {
                    hunks: vec![1],
                    test_hunks: vec![1],
                    title: "Bar and its test".to_owned(),
                },
            ],
        }
    }

    #[tokio::test]
    async fn the_comment_rides_the_same_conversation() {
        let (dir, raw) = rs_repo().await;

        // Scripted up front: the split's answer, then the comment's.
        let (client, log) = MockLlm::new(vec![
            Ok(chunking("One blob", vec![0, 1], vec![1])),
            Ok(two_chunks()),
        ]);
        let mut splitter = Splitter::new(rs_config(), dir.path().to_path_buf(), client);
        let split = splitter.split(&raw).await.expect("first split");
        assert_eq!(split.stack.len(), 1);

        let commented = splitter
            .comment("keep the tests with their code")
            .await
            .expect("comment");

        // One call per turn; the comment call carried the whole history:
        // the summaries turn, the model's own answer, then the comment —
        // and never the raw diff.
        assert_eq!(log.calls().len(), 2);
        let history = log.last_call();
        assert_eq!(history.len(), 3, "{history:?}");
        assert!(
            matches!(&history[0], Message::User(text) if text.contains("Candidate 0")),
            "{history:?}"
        );
        assert!(
            matches!(&history[1], Message::Assistant(text) if text.contains("One blob")),
            "the model's own answer rides as the assistant turn: {history:?}"
        );
        let turn = log.last_turn().expect("the comment turn");
        assert!(turn.contains("keep the tests with their code"), "{turn}");
        assert!(!turn.contains("fn alpha"), "{turn}");
        assert!(!turn.contains("fn omega"), "{turn}");

        // The answer became the stack: two chunks, both titles present.
        assert_eq!(commented.stack.len(), 2);
        let titles: Vec<&str> = commented
            .stack
            .iter()
            .map(|chunk| chunk.title.as_str())
            .collect();
        assert!(titles.contains(&"Foo untouched"), "{titles:?}");
        assert!(titles.contains(&"Bar and its test"), "{titles:?}");
    }

    #[tokio::test]
    async fn successive_comments_all_stay_in_context() {
        let (dir, raw) = rs_repo().await;

        // Three turns: the split, then two comments — every answer stays
        // coverage-clean so no enforcement turn interferes.
        let (client, log) = MockLlm::new(vec![
            Ok(chunking("One blob", vec![0, 1], Vec::new())),
            Ok(two_chunks()),
            Ok(chunking("Back together", vec![0, 1], Vec::new())),
        ]);
        let mut splitter = Splitter::new(rs_config(), dir.path().to_path_buf(), client);
        splitter.split(&raw).await.expect("split");
        splitter
            .comment("keep foo on its own")
            .await
            .expect("first comment");
        splitter
            .comment("actually, foo and bar belong together")
            .await
            .expect("second comment");

        // The last call's history carries both comments and every answer —
        // the model never restarts from scratch.
        assert_eq!(log.calls().len(), 3);
        let history = log.last_call();
        assert_eq!(history.len(), 5, "{history:?}");
        assert!(matches!(&history[0], Message::User(_)), "summaries first");
        assert!(matches!(&history[1], Message::Assistant(_)));
        assert!(
            matches!(&history[2], Message::User(text) if text.contains("keep foo on its own")),
            "{history:?}"
        );
        assert!(matches!(&history[3], Message::Assistant(_)));
        assert!(
            matches!(&history[4], Message::User(text) if text.contains("actually, foo and bar belong together")),
            "{history:?}"
        );
    }

    #[tokio::test]
    async fn a_resumed_session_seeds_the_conversation_from_the_cache() {
        let (dir, raw) = rs_repo().await;

        // The first session: split, then one comment.
        let (client, _log) = MockLlm::new(vec![
            Ok(chunking("One blob", vec![0, 1], vec![1])),
            Ok(two_chunks()),
        ]);
        let mut splitter = Splitter::new(rs_config(), dir.path().to_path_buf(), client);
        splitter.split(&raw).await.expect("split");
        let commented = splitter
            .comment("keep the tests together")
            .await
            .expect("comment");

        // A new session — as the CLI rebuilds it from a cache hit — with
        // the cached analysis and the stack the reviewer last saw.
        let (resumed_client, resumed_log) =
            MockLlm::new(vec![Ok(chunking("Regrouped", vec![0, 1], vec![1]))]);
        let mut resumed = Splitter::new(rs_config(), dir.path().to_path_buf(), resumed_client);
        resumed
            .resume(&raw, commented.analysis, &commented.stack)
            .await
            .expect("resume");
        let regrouped = resumed
            .comment("merge them back into one chunk")
            .await
            .expect("resumed comment");

        // The seeded conversation: the summaries turn, then the grouping
        // the reviewer saw (both titles, in the model's own format), then
        // the new comment. No language server ran; one LLM call.
        assert_eq!(resumed_log.calls().len(), 1);
        let history = resumed_log.last_call();
        assert_eq!(history.len(), 3, "{history:?}");
        assert!(
            matches!(&history[0], Message::User(text) if text.contains("Candidate 0")),
            "{history:?}"
        );
        assert!(
            matches!(&history[1], Message::Assistant(text)
                if text.contains("Foo untouched") && text.contains("Bar and its test")),
            "the cached grouping seeds the assistant turn: {history:?}"
        );
        let turn = resumed_log.last_turn().expect("the comment turn");
        assert!(turn.contains("merge them back into one chunk"), "{turn}");
        assert_eq!(regrouped.stack.len(), 1);
    }

    #[tokio::test]
    async fn comment_coverage_violations_get_repaired() {
        let (dir, raw) = rs_repo().await;

        // The split's answer, then a comment answer missing hunk 1, then
        // the coverage retry covering everything.
        let (client, log) = MockLlm::new(vec![
            Ok(chunking("One blob", vec![0, 1], Vec::new())),
            Ok(chunking("Half", vec![0], Vec::new())),
            Ok(chunking("Whole", vec![0, 1], Vec::new())),
        ]);
        let mut splitter = Splitter::new(rs_config(), dir.path().to_path_buf(), client);
        splitter.split(&raw).await.expect("split");
        let commented = splitter.comment("regroup please").await.expect("comment");

        assert_eq!(
            log.calls().len(),
            3,
            "the split plus the violation re-prompt"
        );
        let violation = log
            .calls()
            .get(2)
            .and_then(|call| call.last().cloned())
            .and_then(|message| match message {
                Message::User(text) => Some(text),
                Message::Assistant(_) => None,
            })
            .expect("the violation turn");
        assert!(violation.contains("coverage"), "{violation}");
        // Every hunk lands somewhere: one chunk holding both.
        assert_eq!(commented.stack.len(), 1);
        assert_eq!(commented.stack[0].hunk_ids, vec![0, 1]);
    }

    #[test]
    fn the_stack_chunking_drops_the_mechanical_chunk() {
        let previous = vec![
            DiffChunk {
                title: "Foo".to_owned(),
                diff: String::new(),
                hunk_ids: vec![0, 1],
                test_hunks: vec![1],
            },
            // The mechanical chunk: no ids, no markers — it never reached
            // the LLM, so it never rides back.
            DiffChunk {
                title: "Non-code changes".to_owned(),
                diff: String::new(),
                hunk_ids: Vec::new(),
                test_hunks: Vec::new(),
            },
        ];
        let chunking = chunking_from_stack(&previous);
        assert_eq!(
            chunking,
            LlmChunking {
                chunks: vec![LlmChunk {
                    hunks: vec![0, 1],
                    test_hunks: vec![1],
                    title: "Foo".to_owned(),
                }],
            }
        );
    }

    #[test]
    fn the_comment_turn_states_the_feedback_and_the_invariants() {
        let turn = comment_turn("keep tests with their code");
        assert!(turn.contains("\"keep tests with their code\""), "{turn}");
        assert!(turn.contains("Every hunk id"), "{turn}");
        // Slim by design: no summaries, no re-rendered groupings — the
        // conversation carries them.
        assert!(!turn.contains("Candidate"), "{turn}");
    }
}
