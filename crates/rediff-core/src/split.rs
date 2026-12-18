//! The core entry point: the [`Splitter`] — one splitting session per diff.
//!
//! The splitter holds the session's state: the diff-derived structures
//! (parsed diff, routes, analysis, summaries), the iteration history, and
//! the persistence of that history through the [`SplitStore`] seam.
//! [`split`](Splitter::split) produces the session's split — served from
//! the store when a history is cached, computed otherwise — and every
//! reviewer comment is one more iteration: it truncates the history to the
//! iteration the comment bases on and asks the LLM with the conversation
//! derived from what survived ([`comment`](Splitter::comment)), so the
//! model corrects its own grouping instead of starting from scratch. The
//! conversation is never state — the history is the single source of
//! truth, so history and context can never drift.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::analysis::Analysis;
use crate::config::RediffConfig;
use crate::error::RediffError;
use crate::llm::{self, LlmClient, Message};
use crate::model::DiffChunk;
use crate::parse::ParsedDiff;
use crate::progress::{NoopObserver, SplitEvent, SplitObserver, SplitStage};
use crate::routing::FileRoute;
use crate::{analysis, finalize, gate, parse, routing, summary};

/// One split iteration: a stack the reviewer could have seen, plus the
/// comment that produced it — `None` for the initial split.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Iteration {
    /// The reviewer comment that produced this iteration, if any.
    pub comment: Option<String>,
    /// The stack order: chunk N builds on the prior chunks.
    pub stack: Vec<DiffChunk>,
}

/// The persisted session record: the analysis plus every surviving
/// iteration, oldest first.
///
/// The analysis is stored once — comments never re-run the language
/// servers, so it is invariant across iterations. The conversation is
/// derived from the history, never stored: summaries come from the
/// analysis, each assistant turn from an iteration's stack, each comment
/// turn from its comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitHistory {
    /// The structural analysis behind every iteration's stack.
    pub analysis: Analysis,
    /// The iterations, oldest first — the initial split included.
    pub iterations: Vec<Iteration>,
}

/// Session persistence: the seam through which a [`Splitter`] loads its
/// starting point and stores every fresh result.
///
/// The same shape as the crate's `LlmClient` seam: core defines the
/// contract, the frontend supplies the implementation (rediff-cli backs it
/// with XDG cache files).
pub trait SplitStore {
    /// The stored history for `key`, when a healthy one exists. A miss —
    /// anything unhealthy about the stored bytes, or an empty iteration
    /// list — is simply `None`: the session computes its split instead.
    fn load(&self, key: &str) -> Option<SplitHistory>;

    /// Persist `history` under `key`. Best-effort by contract: a failed
    /// write costs the *next* session its shortcut, never this one — the
    /// implementation logs and moves on, it does not fail.
    fn store(&self, key: &str, history: &SplitHistory);
}

/// Key version: bump whenever the key inputs or the split semantics
/// change, so stored entries written by an older code shape can never be
/// served for a new one. (v10: entries carry the iteration history — every
/// commented split, traversable from the review loop.)
const KEY_VERSION: &[u8] = b"rediff-session-v10\n";

/// The session's store key: a digest of the version, the raw diff, and the
/// whole config — LSP entries, LLM settings, the token gate; any of it can
/// change the result. The store sees only this opaque token; where it
/// leads and how it is written is the implementation's business.
fn session_key(raw_diff: &str, config: &RediffConfig) -> String {
    let mut hasher = Sha256::new();
    hasher.update(KEY_VERSION);
    hasher.update(raw_diff.as_bytes());
    hasher.update([0]);
    // Serialization cannot fail for this shape; hitting it would be a bug.
    let config = serde_json::to_string(config).expect("config serializes to JSON");
    hasher.update(config.as_bytes());
    // A sha256 digest: 64 lowercase hex digits.
    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize() {
        // Writing to a `String` never fails.
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// The diff-derived state a session carries: its store key, everything the
/// stack build and the summaries need — computed once, reused by every
/// iteration.
struct Prepared {
    /// The session's store key — every fresh history is stored under it.
    key: String,
    parsed: ParsedDiff,
    routes: Vec<FileRoute>,
    analysis: Analysis,
    summaries: Vec<String>,
}

/// One splitting session: the config, the repo, the LLM client, the
/// results store, the iteration history, and the prepared diff state.
///
/// Lifecycle: [`new`](Splitter::new) then [`split`](Splitter::split) — the
/// store's answer decides whether the pipeline runs at all or a cached
/// history is rebuilt from it; [`split_fresh_with`](Self::split_fresh_with)
/// runs the pipeline regardless of the store. After that, every
/// [`comment`](Splitter::comment) is one more iteration: it truncates the
/// history to the iteration the comment bases on (everything newer was
/// built on the abandoned path), asks the LLM with the conversation
/// derived from what survived, and stores the fresh iteration. One session
/// per diff: the history describes exactly one grouping task.
pub struct Splitter<C: LlmClient, S: SplitStore> {
    config: RediffConfig,
    repo: PathBuf,
    client: C,
    store: S,
    /// The iteration history: the initial split and every commented
    /// re-split that survived, oldest first. The conversation is derived
    /// from it on every ask — never carried as separate state.
    iterations: Vec<Iteration>,
    /// The prepared state, set by `split`: `None` until the diff has been
    /// through the pipeline (or a cache hit has rebuilt it).
    prepared: Option<Prepared>,
}

impl<C: LlmClient, S: SplitStore> Splitter<C, S> {
    /// A session over `repo` with `config`, `client`, and `store`: no diff
    /// yet.
    pub const fn new(config: RediffConfig, repo: PathBuf, client: C, store: S) -> Self {
        Self {
            config,
            repo,
            client,
            store,
            iterations: Vec::new(),
            prepared: None,
        }
    }

    /// The iteration history: the initial split and every commented
    /// re-split that survived, oldest first. The review loop traverses it.
    pub fn iterations(&self) -> &[Iteration] {
        &self.iterations
    }

    /// The session's split: token gate → parse → routing → LSP components →
    /// per-hunk summaries → the conversation's opening turn → validate &
    /// finalize — unless the store already holds a history for this diff
    /// and config, in which case the session rebuilds from it (no servers,
    /// no LLM call) and the newest iteration comes back.
    ///
    /// The CLI fetches the raw diff first, then calls this. Stage costs
    /// land in the log (debug per stage, info for the total). A
    /// mechanical-only diff never reaches a provider — there is nothing to
    /// group.
    pub async fn split(&mut self, raw_diff: &str) -> Result<Iteration, RediffError> {
        self.split_with(raw_diff, Arc::new(NoopObserver)).await
    }

    /// [`split`](Self::split) with an observer: every stage boundary and
    /// counted item of the pipeline rides through it. Callers with nothing
    /// to listen pass nothing; the desktop front-end backs the observer
    /// with a channel into the review screen.
    pub async fn split_with(
        &mut self,
        raw_diff: &str,
        observer: Arc<dyn SplitObserver>,
    ) -> Result<Iteration, RediffError> {
        let key = session_key(raw_diff, &self.config);
        // An empty iteration list means a store that cannot be trusted —
        // the `let ... &&` folds it into the miss and the session
        // recomputes rather than resuming into nothing.
        if let Some(history) = self.store.load(&key)
            && let Some(latest) = history.iterations.last().cloned()
        {
            tracing::info!("cache hit — {} iterations", history.iterations.len());
            observer.on_event(&SplitEvent::Note(format!(
                "restored from the cache — {} iteration(s)",
                history.iterations.len()
            )));
            self.resume(raw_diff, key, &history.analysis, &history.iterations)
                .await?;
            return Ok(latest);
        }
        tracing::info!("cache miss — running the split");
        self.run_pipeline(raw_diff, key, observer).await
    }

    /// The session's split computed fresh: the store is bypassed
    /// entirely — the pipeline runs even when a history for this very
    /// diff sits in the cache — and the fresh history replaces whatever
    /// the store held under the key.
    ///
    /// An explicit "run the split again" is what this is for: serving
    /// the cached grouping back would answer the click with no change at
    /// all. Reopening a review wants the shortcut
    /// ([`split_with`](Self::split_with)); a deliberate re-split wants
    /// the pipeline — the progress events show it running.
    pub async fn split_fresh_with(
        &mut self,
        raw_diff: &str,
        observer: Arc<dyn SplitObserver>,
    ) -> Result<Iteration, RediffError> {
        let key = session_key(raw_diff, &self.config);
        tracing::info!("running the split fresh — the store is bypassed");
        self.run_pipeline(raw_diff, key, observer).await
    }

    /// The pipeline both split entry points share: gate → parse → routing
    /// → LSP components → per-hunk summaries → the conversation's opening
    /// turn → validate & finalize. The fresh history becomes the
    /// session's and replaces whatever the store held under the key.
    async fn run_pipeline(
        &mut self,
        raw_diff: &str,
        key: String,
        observer: Arc<dyn SplitObserver>,
    ) -> Result<Iteration, RediffError> {
        let started = Instant::now();
        gate::check_token_gate(self.config.diffs.max_tokens, raw_diff)?;
        let parsed = parse::parse_diff(raw_diff)?;
        observer.on_event(&SplitEvent::Stage(SplitStage::Routing));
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
        observer.on_event(&SplitEvent::Stage(SplitStage::Analyzing));
        let analysis = analysis::analyze(
            &self.config,
            &parsed,
            &routes,
            &self.repo,
            Arc::clone(&observer),
        )
        .await?;
        tracing::debug!(stage = "analysis", ms = stage.elapsed().as_millis());

        // The LLM never sees raw diffs — only the compact structural
        // summaries, as the conversation's opening turn. The conversation
        // is local to this run: the history records the outcome, not the
        // turns.
        let stage = Instant::now();
        let summaries = summary::summarize(&analysis);
        let mut conversation = Vec::new();
        let assignments = if summaries.is_empty() {
            tracing::info!("no candidates — the LLM pass skips the call");
            llm::LlmChunking { chunks: Vec::new() }
        } else {
            tracing::info!(
                candidates = summaries.len(),
                "asking the LLM to group the changes"
            );
            observer.on_event(&SplitEvent::Stage(SplitStage::Grouping));
            llm::ask(
                &mut conversation,
                llm::build_prompt(&summaries),
                &mut self.client,
                &*observer,
            )
            .await?
        };
        tracing::info!(chunks = assignments.chunks.len(), "the LLM answered");
        tracing::debug!(stage = "llm", ms = stage.elapsed().as_millis());

        let stage = Instant::now();
        let prepared = Prepared {
            // The key rides into the prepared state: every later history
            // is stored under it.
            key,
            parsed,
            routes,
            analysis,
            summaries,
        };
        observer.on_event(&SplitEvent::Stage(SplitStage::Finalizing));
        let stack = finalize_tail(
            assignments,
            &prepared,
            &mut conversation,
            &mut self.client,
            &*observer,
        )
        .await?;
        self.prepared = Some(prepared);
        let iteration = Iteration {
            comment: None,
            stack,
        };
        self.iterations = vec![iteration.clone()];
        self.store_history();
        tracing::debug!(stage = "finalize", ms = stage.elapsed().as_millis());

        tracing::info!(
            chunks = iteration.stack.len(),
            ms = started.elapsed().as_millis(),
            "split done"
        );
        Ok(iteration)
    }

    /// Rebuild the session from a stored history — the analysis and every
    /// iteration it holds. No language server spawns; the conversation is
    /// derived from the history on the next ask, so the first comment
    /// rides the full context of every earlier one.
    ///
    /// The raw diff is re-parsed and re-routed (cheap — pure string work
    /// plus a few stat calls): the stack build needs the verbatim texts,
    /// and the store holds neither.
    async fn resume(
        &mut self,
        raw_diff: &str,
        key: String,
        analysis: &Analysis,
        iterations: &[Iteration],
    ) -> Result<(), RediffError> {
        gate::check_token_gate(self.config.diffs.max_tokens, raw_diff)?;
        let parsed = parse::parse_diff(raw_diff)?;
        let routes = routing::route_files(&self.config, &parsed, &self.repo).await;
        let summaries = summary::summarize(analysis);
        self.iterations = iterations.to_vec();
        self.prepared = Some(Prepared {
            key,
            parsed,
            routes,
            analysis: analysis.clone(),
            summaries,
        });
        Ok(())
    }

    /// A reviewer comment on the viewed iteration (`base` indexes the
    /// history): the history truncates to it — everything newer was built
    /// on the path being abandoned — and the conversation derived from
    /// what survived carries the comment as the next turn. The model sees
    /// its own groupings and every earlier comment, so it corrects rather
    /// than rebuilds; coverage and review-size enforcement run over the
    /// answer as they do on the first split. The fresh iteration is
    /// appended and the whole history stored before it leaves.
    ///
    /// A mechanical-only session (no analyzed hunks) never reaches a
    /// provider — the comment cannot change a stack the LLM never saw:
    /// the iteration comes back as-is, nothing appended, nothing stored.
    pub async fn comment(&mut self, comment: &str, base: usize) -> Result<Iteration, RediffError> {
        self.comment_with(comment, base, Arc::new(NoopObserver))
            .await
    }

    /// [`comment`](Self::comment) with an observer: the regrouping rides
    /// the same progress seam as the first split — the grouping call and
    /// the enforcement tail — so a regenerate reads no differently from
    /// the review screen.
    pub async fn comment_with(
        &mut self,
        comment: &str,
        base: usize,
        observer: Arc<dyn SplitObserver>,
    ) -> Result<Iteration, RediffError> {
        let Some(prepared) = self.prepared.as_ref() else {
            return Err(RediffError::State(
                "comment() before split() — there is nothing to regroup".to_owned(),
            ));
        };
        if base >= self.iterations.len() {
            return Err(RediffError::State(format!(
                "comment base {base} is outside the {} iterations",
                self.iterations.len()
            )));
        }
        if prepared.summaries.is_empty() {
            tracing::info!("no LLM-classified changes — the comment returns the iteration as-is");
            return Ok(self.iterations[base].clone());
        }

        // Everything newer than the base was built on the path being
        // abandoned: the history stays linear.
        self.iterations.truncate(base + 1);

        tracing::info!("the reviewer's comment joins the conversation");
        let mut conversation = seed_conversation(&self.iterations, &prepared.summaries);
        observer.on_event(&SplitEvent::Stage(SplitStage::Grouping));
        let assignments = llm::ask(
            &mut conversation,
            comment_turn(comment),
            &mut self.client,
            &*observer,
        )
        .await?;
        tracing::info!(chunks = assignments.chunks.len(), "the LLM answered");

        observer.on_event(&SplitEvent::Stage(SplitStage::Finalizing));
        let stack = finalize_tail(
            assignments,
            prepared,
            &mut conversation,
            &mut self.client,
            &*observer,
        )
        .await?;
        let iteration = Iteration {
            comment: Some(comment.to_owned()),
            stack,
        };
        self.iterations.push(iteration.clone());
        self.store_history();
        Ok(iteration)
    }

    /// Persist the whole history — the analysis plus every surviving
    /// iteration — under the session's key.
    fn store_history(&self) {
        let Some(prepared) = self.prepared.as_ref() else {
            return;
        };
        let history = SplitHistory {
            analysis: prepared.analysis.clone(),
            iterations: self.iterations.clone(),
        };
        self.store.store(&prepared.key, &history);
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
    observer: &dyn SplitObserver,
) -> Result<Vec<DiffChunk>, RediffError> {
    let universe = finalize::Universe::new(&prepared.analysis);
    let assignments =
        finalize::ensure_coverage(assignments, &universe, conversation, client, observer).await?;
    let assignments =
        finalize::ensure_reviewable(assignments, &universe, conversation, client, observer).await?;
    Ok(finalize::build_stack(
        &assignments,
        &prepared.analysis,
        &prepared.parsed,
        &prepared.routes,
    ))
}

/// The conversation a comment rides: rebuilt from the iteration history —
/// the summaries turn, then every iteration's comment and grouping in
/// order. Derived, never stored: the history is the single source of
/// truth, so truncating it truncates the context with it.
fn seed_conversation(iterations: &[Iteration], summaries: &[String]) -> Vec<Message> {
    let mut conversation = Vec::new();
    if summaries.is_empty() {
        // Mechanical-only: there was never a grouping conversation.
        return conversation;
    }
    conversation.push(Message::User(llm::build_prompt(summaries)));
    for iteration in iterations {
        if let Some(comment) = &iteration.comment {
            conversation.push(Message::User(comment_turn(comment)));
        }
        conversation.push(llm::assistant_turn(&chunking_from_stack(&iteration.stack)));
    }
    conversation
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
    use std::cell::RefCell;
    use std::collections::{BTreeMap, VecDeque};
    use std::rc::Rc;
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

    /// An in-memory [`SplitStore`]: the session's history, the key ignored
    /// — the tests never know the key the splitter computed. Cloning
    /// shares it: two splitters over one clone model the store outliving
    /// a session.
    #[derive(Clone, Default)]
    struct MemoryStore(Rc<RefCell<Option<SplitHistory>>>);

    impl SplitStore for MemoryStore {
        fn load(&self, _key: &str) -> Option<SplitHistory> {
            self.0.borrow().clone()
        }

        fn store(&self, _key: &str, history: &SplitHistory) {
            *self.0.borrow_mut() = Some(history.clone());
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
        let mut splitter = Splitter::new(
            config(None),
            dir.path().to_path_buf(),
            UnusedLlm,
            MemoryStore::default(),
        );
        let iteration = splitter.split("").await.expect("empty diff splits");
        assert_eq!(iteration.stack, Vec::<DiffChunk>::new());
    }

    #[tokio::test]
    async fn the_token_gate_fires_before_anything_else() {
        let dir = TempDir::new().expect("temp dir");
        // Limit of 1 token; any real diff text exceeds it. The gate must
        // fire before parse or routing do any work.
        let raw = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n-a\n+b\n";
        let mut splitter = Splitter::new(
            config(Some(1)),
            dir.path().to_path_buf(),
            UnusedLlm,
            MemoryStore::default(),
        );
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
        let mut splitter = Splitter::new(
            config(None),
            dir.path().to_path_buf(),
            UnusedLlm,
            MemoryStore::default(),
        );
        let iteration = splitter.split(&raw).await.expect("pipeline completes");
        assert_eq!(iteration.stack.len(), 1);
        assert_eq!(iteration.stack[0].title, "Non-code changes");
        assert!(
            iteration.stack[0].diff.contains("f.txt"),
            "{}",
            iteration.stack[0].diff
        );
    }

    /// The progress recorder: every event the pipeline reported, in order.
    #[derive(Clone, Default)]
    struct Recorder(std::sync::Arc<std::sync::Mutex<Vec<SplitEvent>>>);

    impl Recorder {
        fn events(&self) -> Vec<SplitEvent> {
            self.0.lock().expect("uncontended").clone()
        }
    }

    impl SplitObserver for Recorder {
        fn on_event(&self, event: &SplitEvent) {
            self.0.lock().expect("uncontended").push(event.clone());
        }
    }

    /// A diff with one analyzed candidate: an lsp entry claiming `.txt`
    /// whose server is deliberately missing — the group degrades (a Note
    /// on the way through) and the hunk stands alone as a candidate, so
    /// the LLM pass runs.
    async fn candidate_diff(dir: &std::path::Path) -> String {
        std::fs::write(dir.join("f.txt"), "after\n").expect("rewrite");
        crate::git::fetch_diff(dir, "HEAD").await.expect("fetch")
    }

    /// The config the candidate diff needs: one lsp entry claiming the
    /// filetype — with a root marker the test repo has — and a command
    /// that cannot exist.
    fn txt_lsp_config() -> RediffConfig {
        let mut config = config(None);
        config.lsp = vec![LspConfig {
            cmd: vec!["definitely-not-a-language-server".to_string()],
            filetypes: vec!["txt".to_string()],
            root_markers: vec![".git".to_string()],
            language_ids: BTreeMap::new(),
        }];
        config
    }

    /// One chunk holding the diff's single hunk.
    fn single_chunk() -> LlmChunking {
        LlmChunking {
            chunks: vec![LlmChunk {
                hunks: vec![0],
                test_hunks: vec![],
                title: "The change".to_owned(),
            }],
        }
    }

    #[tokio::test]
    async fn the_split_reports_its_stages_in_order() {
        let dir = repo_with_commit();
        let raw = candidate_diff(dir.path()).await;
        let recorder = Recorder::default();
        let (llm, _log) = MockLlm::new(vec![Ok(single_chunk())]);
        let mut splitter = Splitter::new(
            txt_lsp_config(),
            dir.path().to_path_buf(),
            llm,
            MemoryStore::default(),
        );
        splitter
            .split_with(&raw, Arc::new(recorder.clone()))
            .await
            .expect("the split completes");

        let events = recorder.events();
        let stages: Vec<SplitStage> = events
            .iter()
            .filter_map(|event| match event {
                SplitEvent::Stage(stage) => Some(*stage),
                _ => None,
            })
            .collect();
        assert_eq!(
            stages,
            vec![
                SplitStage::Routing,
                SplitStage::Analyzing,
                SplitStage::Grouping,
                SplitStage::Finalizing,
            ]
        );
        // The degraded group names itself on the way through.
        assert!(
            events.iter().any(
                |event| matches!(event, SplitEvent::Note(note) if note.contains("failed to start"))
            ),
            "the degraded server must speak up: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_cache_hit_reports_the_shortcut() {
        let dir = repo_with_commit();
        let raw = candidate_diff(dir.path()).await;
        let store = MemoryStore::default();
        let (llm, _log) = MockLlm::new(vec![Ok(single_chunk())]);
        Splitter::new(
            txt_lsp_config(),
            dir.path().to_path_buf(),
            llm,
            store.clone(),
        )
        .split_with(&raw, Arc::new(Recorder::default()))
        .await
        .expect("the first split stores its history");

        // A second session over the same store: the cache answers, and the
        // progress line names the shortcut before anything else.
        let recorder = Recorder::default();
        Splitter::new(txt_lsp_config(), dir.path().to_path_buf(), UnusedLlm, store)
            .split_with(&raw, Arc::new(recorder.clone()))
            .await
            .expect("the cached split resumes");
        let events = recorder.events();
        assert!(
            matches!(events.first(), Some(SplitEvent::Note(note)) if note.contains("cache")),
            "the cache hit must name itself first: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_fresh_split_ignores_the_store_and_replaces_its_history() {
        let dir = repo_with_commit();
        let raw = candidate_diff(dir.path()).await;
        let store = MemoryStore::default();

        // The first split stores its history.
        let (llm, log) = MockLlm::new(vec![Ok(single_chunk())]);
        Splitter::new(
            txt_lsp_config(),
            dir.path().to_path_buf(),
            llm,
            store.clone(),
        )
        .split_with(&raw, Arc::new(Recorder::default()))
        .await
        .expect("the first split stores its history");
        assert_eq!(log.calls().len(), 1);

        // A fresh split over the very same diff: the store holds a history
        // for it, but the pipeline runs anyway — the LLM is asked again.
        // A cache answer would leave this mock untouched.
        let fresh_chunking = LlmChunking {
            chunks: vec![LlmChunk {
                hunks: vec![0],
                test_hunks: vec![],
                title: "Fresh take".to_owned(),
            }],
        };
        let (llm, log) = MockLlm::new(vec![Ok(fresh_chunking)]);
        Splitter::new(
            txt_lsp_config(),
            dir.path().to_path_buf(),
            llm,
            store.clone(),
        )
        .split_fresh_with(&raw, Arc::new(Recorder::default()))
        .await
        .expect("the fresh split runs");
        assert_eq!(
            log.calls().len(),
            1,
            "the pipeline must run despite the cached history"
        );

        // The fresh history replaced the stored one: reopening the review
        // serves it from the cache — `UnusedLlm` panics if anything asks
        // the LLM again.
        let reopened = Splitter::new(txt_lsp_config(), dir.path().to_path_buf(), UnusedLlm, store)
            .split_with(&raw, Arc::new(Recorder::default()))
            .await
            .expect("the fresh history resumes");
        assert_eq!(reopened.stack[0].title, "Fresh take");
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_names_itself_on_the_progress_line() {
        let dir = repo_with_commit();
        let raw = candidate_diff(dir.path()).await;
        let recorder = Recorder::default();
        let (llm, _log) = MockLlm::new(vec![
            Err(LlmError::Transient("boom".to_owned())),
            Ok(single_chunk()),
        ]);
        let mut splitter = Splitter::new(
            txt_lsp_config(),
            dir.path().to_path_buf(),
            llm,
            MemoryStore::default(),
        );
        splitter
            .split_with(&raw, Arc::new(recorder.clone()))
            .await
            .expect("the retry recovers");
        let events = recorder.events();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, SplitEvent::Note(note) if note.contains("retrying"))),
            "the retry must be named: {events:?}"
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
        let mut splitter = Splitter::new(
            lsp_config,
            dir.path().to_path_buf(),
            UnusedLlm,
            MemoryStore::default(),
        );
        let iteration = splitter
            .split(&raw)
            .await
            .expect("pipeline completes without a server");
        assert_eq!(iteration.stack.len(), 1);
        assert_eq!(iteration.stack[0].title, "Non-code changes");
    }

    #[tokio::test]
    async fn a_comment_on_a_mechanical_session_never_reaches_the_llm() {
        let dir = repo_with_commit();
        std::fs::write(dir.path().join("f.txt"), "after\n").expect("rewrite");
        let raw = crate::git::fetch_diff(dir.path(), "HEAD")
            .await
            .expect("fetch");

        // The first split produces the mechanical iteration without a
        // call.
        let store = MemoryStore::default();
        let mut splitter = Splitter::new(
            config(None),
            dir.path().to_path_buf(),
            UnusedLlm,
            store.clone(),
        );
        let iteration = splitter.split(&raw).await.expect("pipeline completes");

        // A second session over the same store: a cache hit rebuilds it,
        // and a comment cannot steer a grouping the LLM never saw — it
        // comes back as-is, nothing appended, nothing stored. UnusedLlm
        // panics if it is ever called.
        let mut resumed = Splitter::new(
            config(None),
            dir.path().to_path_buf(),
            UnusedLlm,
            store.clone(),
        );
        resumed
            .split(&raw)
            .await
            .expect("the store hit rebuilds the session");
        let commented = resumed
            .comment("split this differently", 0)
            .await
            .expect("mechanical comment completes");
        assert_eq!(commented.stack, iteration.stack);
        assert_eq!(resumed.iterations().len(), 1);
        let stored = store.load("whatever").expect("the history stands");
        assert_eq!(stored.iterations.len(), 1, "the comment appended nothing");
    }

    #[tokio::test]
    async fn comment_before_split_is_an_error() {
        let dir = TempDir::new().expect("temp dir");
        let mut splitter = Splitter::new(
            config(None),
            dir.path().to_path_buf(),
            UnusedLlm,
            MemoryStore::default(),
        );
        let err = splitter
            .comment("regroup please", 0)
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
        let mut splitter = Splitter::new(
            rs_config(),
            dir.path().to_path_buf(),
            client,
            MemoryStore::default(),
        );
        let iteration = splitter.split(&raw).await.expect("first split");
        assert_eq!(iteration.stack.len(), 1);

        let commented = splitter
            .comment("keep the tests with their code", 0)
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

        // The answer became the iteration: two chunks, both titles
        // present, and the comment rides along in the history.
        assert_eq!(commented.stack.len(), 2);
        let titles: Vec<&str> = commented
            .stack
            .iter()
            .map(|chunk| chunk.title.as_str())
            .collect();
        assert!(titles.contains(&"Foo untouched"), "{titles:?}");
        assert!(titles.contains(&"Bar and its test"), "{titles:?}");
        assert_eq!(splitter.iterations().len(), 2);
        assert_eq!(
            splitter.iterations()[1].comment.as_deref(),
            Some("keep the tests with their code")
        );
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
        let mut splitter = Splitter::new(
            rs_config(),
            dir.path().to_path_buf(),
            client,
            MemoryStore::default(),
        );
        splitter.split(&raw).await.expect("split");
        splitter
            .comment("keep foo on its own", 0)
            .await
            .expect("first comment");
        splitter
            .comment("actually, foo and bar belong together", 1)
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
            matches!(
                &history[2],
                Message::User(text) if text.contains("keep foo on its own")
            ),
            "{history:?}"
        );
        assert!(matches!(&history[3], Message::Assistant(_)));
        assert!(
            matches!(
                &history[4],
                Message::User(text) if text.contains("actually, foo and bar belong together")
            ),
            "{history:?}"
        );
    }

    #[tokio::test]
    async fn commenting_from_an_older_iteration_truncates_the_newer_ones() {
        let (dir, raw) = rs_repo().await;

        // Four turns: the split, then three comments — the last one bases
        // on iteration 1 while iterations 2 and 3 exist.
        let store = MemoryStore::default();
        let (client, log) = MockLlm::new(vec![
            Ok(chunking("One blob", vec![0, 1], Vec::new())),
            Ok(two_chunks()),
            Ok(chunking("Back together", vec![0, 1], Vec::new())),
            Ok(chunking("Final", vec![0, 1], Vec::new())),
        ]);
        let mut splitter =
            Splitter::new(rs_config(), dir.path().to_path_buf(), client, store.clone());
        splitter.split(&raw).await.expect("split");
        splitter
            .comment("first change", 0)
            .await
            .expect("first comment");
        splitter
            .comment("second change", 1)
            .await
            .expect("second comment");
        assert_eq!(splitter.iterations().len(), 3);

        // The third comment bases on iteration 0: everything newer was
        // built on the abandoned path and drops out.
        let fresh = splitter
            .comment("back to the start, differently", 0)
            .await
            .expect("comment from the base");
        assert_eq!(splitter.iterations().len(), 2);
        assert_eq!(
            fresh.comment.as_deref(),
            Some("back to the start, differently")
        );

        // The conversation carried only what survived: summaries, the
        // first iteration's answer, then the comment — iterations 2 and 3
        // are gone from the context with the history.
        let history = log.last_call();
        assert_eq!(history.len(), 3, "{history:?}");
        assert!(matches!(&history[0], Message::User(_)), "summaries first");
        assert!(
            matches!(&history[1], Message::Assistant(text) if text.contains("One blob")),
            "{history:?}"
        );
        assert!(
            matches!(&history[2], Message::User(text) if text.contains("back to the start")),
            "{history:?}"
        );

        // The truncated history is what got stored.
        let stored = store.load("whatever").expect("stored");
        assert_eq!(stored.iterations.len(), 2);
        assert_eq!(
            stored.iterations[1].comment.as_deref(),
            Some("back to the start, differently")
        );
    }

    #[tokio::test]
    async fn a_store_hit_rebuilds_the_session_with_full_context() {
        let (dir, raw) = rs_repo().await;

        // The first session: split, then one comment — the store ends up
        // holding two iterations.
        let store = MemoryStore::default();
        let (client, _log) = MockLlm::new(vec![
            Ok(chunking("One blob", vec![0, 1], vec![1])),
            Ok(two_chunks()),
        ]);
        let mut splitter =
            Splitter::new(rs_config(), dir.path().to_path_buf(), client, store.clone());
        splitter.split(&raw).await.expect("split");
        splitter
            .comment("keep the tests together", 0)
            .await
            .expect("comment");

        // A new session over the same store — the cache-hit path. Its
        // `split` asks nothing (the store answers) and hands back the
        // newest iteration; the comment then rides the full derived
        // context: both groupings and the comment between them.
        let (resumed_client, resumed_log) =
            MockLlm::new(vec![Ok(chunking("Regrouped", vec![0, 1], vec![1]))]);
        let mut resumed =
            Splitter::new(rs_config(), dir.path().to_path_buf(), resumed_client, store);
        let hit = resumed.split(&raw).await.expect("the store hit serves");
        assert_eq!(hit.stack.len(), 2, "the newest iteration comes back");
        assert!(
            resumed_log.calls().is_empty(),
            "the hit asked the LLM nothing"
        );

        let base = resumed.iterations().len() - 1;
        let regrouped = resumed
            .comment("merge them back into one chunk", base)
            .await
            .expect("resumed comment");
        assert_eq!(resumed_log.calls().len(), 1);
        let history = resumed_log.last_call();
        assert_eq!(history.len(), 5, "{history:?}");
        assert!(
            matches!(&history[0], Message::User(text) if text.contains("Candidate 0")),
            "{history:?}"
        );
        assert!(
            matches!(&history[1], Message::Assistant(text) if text.contains("One blob")),
            "the first grouping seeds the conversation: {history:?}"
        );
        assert!(
            matches!(
                &history[2],
                Message::User(text) if text.contains("keep the tests together")
            ),
            "the stored comment rides along: {history:?}"
        );
        assert!(
            matches!(&history[3], Message::Assistant(text)
                if text.contains("Foo untouched") && text.contains("Bar and its test")),
            "the newest grouping seeds the conversation: {history:?}"
        );
        let turn = resumed_log.last_turn().expect("the comment turn");
        assert!(turn.contains("merge them back into one chunk"), "{turn}");
        assert_eq!(regrouped.stack.len(), 1);
    }

    #[tokio::test]
    async fn the_comment_stores_the_fresh_iteration() {
        let (dir, raw) = rs_repo().await;

        let store = MemoryStore::default();
        let (client, _log) = MockLlm::new(vec![
            Ok(chunking("One blob", vec![0, 1], Vec::new())),
            Ok(two_chunks()),
        ]);
        let mut splitter =
            Splitter::new(rs_config(), dir.path().to_path_buf(), client, store.clone());
        splitter.split(&raw).await.expect("split");
        let commented = splitter
            .comment("keep them apart", 0)
            .await
            .expect("comment");

        // The store now reflects the full history: both iterations, the
        // comment attached to the fresh one.
        let stored = store.load("whatever-the-key-is").expect("stored");
        assert_eq!(stored.iterations.len(), 2);
        assert_eq!(stored.iterations[1], commented);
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
        let mut splitter = Splitter::new(
            rs_config(),
            dir.path().to_path_buf(),
            client,
            MemoryStore::default(),
        );
        splitter.split(&raw).await.expect("split");
        let commented = splitter
            .comment("regroup please", 0)
            .await
            .expect("comment");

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

    #[tokio::test]
    async fn a_comment_base_outside_the_history_is_an_error() {
        let (dir, raw) = rs_repo().await;
        let (client, _log) = MockLlm::new(vec![Ok(chunking("One blob", vec![0, 1], Vec::new()))]);
        let mut splitter = Splitter::new(
            rs_config(),
            dir.path().to_path_buf(),
            client,
            MemoryStore::default(),
        );
        splitter.split(&raw).await.expect("split");
        // One iteration exists; base 1 is outside it.
        let err = splitter
            .comment("regroup please", 1)
            .await
            .expect_err("the base must exist");
        match err {
            RediffError::State(message) => assert!(message.contains("outside"), "{message}"),
            other => panic!("expected State, got {other:?}"),
        }
    }

    #[test]
    fn the_conversation_seeds_from_the_iteration_history() {
        let summaries = vec!["Candidate 0\n  hunks:\n    #0 a.rs:1-1".to_owned()];
        let iterations = vec![
            Iteration {
                comment: None,
                stack: vec![DiffChunk {
                    title: "First".to_owned(),
                    diff: String::new(),
                    hunk_ids: vec![0],
                    test_hunks: Vec::new(),
                }],
            },
            Iteration {
                comment: Some("keep them apart".to_owned()),
                stack: vec![DiffChunk {
                    title: "Second".to_owned(),
                    diff: String::new(),
                    hunk_ids: vec![1],
                    test_hunks: Vec::new(),
                }],
            },
        ];
        let conversation = seed_conversation(&iterations, &summaries);
        assert_eq!(conversation.len(), 4);
        assert!(matches!(&conversation[0], Message::User(text) if text.contains("Candidate 0")));
        assert!(matches!(
            &conversation[1],
            Message::Assistant(text) if text.contains("First")
        ));
        assert!(
            matches!(&conversation[2], Message::User(text) if text.contains("keep them apart")),
            "the comment that produced an iteration rides before it"
        );
        assert!(matches!(
            &conversation[3],
            Message::Assistant(text) if text.contains("Second")
        ));

        // Mechanical-only: no summaries, no conversation.
        assert_eq!(seed_conversation(&iterations, &[]), Vec::<Message>::new());
    }

    #[test]
    fn the_session_key_follows_diff_and_config() {
        let config = config(None);
        let base = session_key("diff one", &config);
        assert_eq!(
            base,
            session_key("diff one", &config),
            "stable across calls"
        );
        assert_ne!(
            base,
            session_key("diff two", &config),
            "a changed diff re-keys"
        );

        let mut other = config;
        other.llm.model = "other-model".to_owned();
        assert_ne!(
            base,
            session_key("diff one", &other),
            "a changed config re-keys"
        );

        assert_eq!(base.len(), 64);
        assert!(base.chars().all(|c| c.is_ascii_hexdigit()));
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
