//! The LLM pass: a conversation over the per-hunk summaries — never raw
//! diffs — whose structured answers assign every hunk to a chunk. Re-prompts
//! (coverage violations, oversize splits, reviewer comments) are turns of
//! the same conversation, so the model reads its own grouping back instead
//! of starting from scratch.
//!
//! The seam is the [`LlmClient`] trait: tests drive canned responses
//! through it; [`rig`](rig) is the real implementation on `rig-core`. The
//! retry policy lives here, above the seam: transient failures
//! (429/5xx/network) get up to two retries with exponential backoff,
//! everything else fails the run at once.

pub mod rig;

use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::RediffError;
use crate::progress::{SplitEvent, SplitObserver};

/// One turn of the grouping conversation: the reviewer's side (summaries,
/// comments, violation notices) or the model's side (a grouping answer in
/// its own JSON format). The system preamble is not a turn — the client
/// carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    User(String),
    Assistant(String),
}

/// The assistant turn carrying a grouping answer: the chunking in its own
/// JSON format — on the next turn the model reads its own grouping back.
pub fn assistant_turn(chunking: &LlmChunking) -> Message {
    // Serialization cannot fail for this shape; hitting it would be a bug.
    Message::Assistant(serde_json::to_string(chunking).expect("the chunking shape serializes"))
}

/// The LLM's answer: chunk assignments. Structured output enforces the
/// shape at the provider, so prose is never parsed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LlmChunking {
    /// The proposed chunks, in the LLM's order — advisory only; structural
    /// validation has the final say.
    pub chunks: Vec<LlmChunk>,
}

/// One proposed chunk: hunks, a title, and the test markers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LlmChunk {
    /// The hunk ids assigned to this chunk — the summaries' `#N` ids. Every
    /// hunk id must appear in exactly one chunk.
    pub hunks: Vec<usize>,
    /// The ids of this chunk's hunks that are test changes — tests,
    /// fixtures, snapshots — a subset of `hunks`. Later features consume
    /// the markers; an empty list means no test changes.
    pub test_hunks: Vec<usize>,
    /// A short title naming the change; the CLI slugifies titles for
    /// filenames.
    pub title: String,
}

/// The system preamble: the goal, not "split this". The output shape is
/// machine-enforced through the request schema, so the prose carries the
/// grouping intent and nothing else.
const SYSTEM_PROMPT: &str = "\
You receive structural summaries of a large git diff and group them into \
the most reviewable units: each chunk should be a coherent change a reviewer \
can understand and approve on its own.

Each candidate lists its hunks with ids (#N), the files and line ranges they \
touch, the symbols they add or modify, and the links between them. Keep \
linked hunks together where they form one change; split a candidate whose \
hunks belong to different changes. A chunk is one change, not a whole area: \
a candidate spanning many hunks or files usually contains several changes — \
split it into them instead of grouping everything about one feature or \
module together. When in doubt, split: a reviewer should be able to take in \
a chunk in one sitting.

The chunks form the review stack in the order you list them — the reviewer \
reads them top to bottom, and each chunk may build on the ones before it. \
Propose that order: what a later chunk builds on comes earlier. Ordering \
arranges the chunks, it never decides their contents — hunks that form one \
change stay in one chunk however the order lands. Structural validation \
has the final say on order.

Every hunk id must appear in exactly one chunk. Give each chunk a short \
title naming the change.

Tests belong with the functionality they test: a change's tests go in the \
same chunk as the code they verify, so a reviewer can see both together.

For each chunk, list in test_hunks the ids of its hunks that are test \
changes — tests, fixtures, snapshots — and leave test_hunks empty when the \
chunk changes no tests.";

/// The user-side prompt: the per-hunk summary blocks, one per candidate,
/// separated by blank lines. The conversation's opening turn.
pub fn build_prompt(summaries: &[String]) -> String {
    summaries.join("\n\n")
}

/// Why an LLM call failed, classified for the retry policy.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LlmError {
    /// 429/5xx/network: the same request may succeed on a later attempt.
    #[error("{0}")]
    Transient(String),
    /// The request will fail the same way every time: bad credentials, an
    /// option the model cannot honour, a context window it outgrew, an
    /// answer outside its schema.
    #[error("{0}")]
    Fatal(String),
}

impl From<LlmError> for RediffError {
    fn from(err: LlmError) -> Self {
        match err {
            LlmError::Transient(message) | LlmError::Fatal(message) => Self::Llm(message),
        }
    }
}

/// The seam the conversation drives: one completion over the full message
/// history — its last message the new user turn — the structured answer
/// out. [`rig::RigClient`] is the real implementation; tests drive canned
/// responses through this trait.
// AFIT on purpose: the trait has one implementation family (rig plus the
// test mocks), and nothing requires `Send` on the futures it produces.
#[allow(async_fn_in_trait)]
pub trait LlmClient {
    async fn complete(&mut self, messages: &[Message]) -> Result<LlmChunking, LlmError>;
}

/// Attempt cap: the first try plus two retries.
const MAX_ATTEMPTS: usize = 3;

/// Backoff base: the wait doubles per failed attempt — 1 s, then 2 s.
const BACKOFF_BASE: Duration = Duration::from_secs(1);

/// One conversation turn: push `user` as the next user message, run the
/// completion under the retry policy over the whole history, and append the
/// answer as the assistant turn. The conversation is the state — every
/// re-prompt (coverage, oversize, reviewer comment) is just the next turn,
/// so the model always sees its own previous groupings.
pub async fn ask<C: LlmClient>(
    conversation: &mut Vec<Message>,
    user: String,
    client: &mut C,
    observer: &dyn SplitObserver,
) -> Result<LlmChunking, RediffError> {
    conversation.push(Message::User(user));
    let chunking = complete_with_retries(conversation, client, observer).await?;
    conversation.push(assistant_turn(&chunking));
    Ok(chunking)
}

/// One completion under the retry policy: transient failures retry with
/// exponential backoff up to [`MAX_ATTEMPTS`]; fatal failures return at
/// once — repeating them cannot help. The history is sent as-is; its last
/// message is the turn being answered. Every retry is a wait the progress
/// line names — the backoff sleeps are the longest silent stretches a
/// split has.
async fn complete_with_retries<C: LlmClient>(
    conversation: &[Message],
    client: &mut C,
    observer: &dyn SplitObserver,
) -> Result<LlmChunking, RediffError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match client.complete(conversation).await {
            Ok(chunking) => return Ok(chunking),
            Err(LlmError::Fatal(message)) => return Err(RediffError::Llm(message)),
            Err(LlmError::Transient(message)) => {
                if attempt >= MAX_ATTEMPTS {
                    return Err(RediffError::Llm(format!(
                        "the LLM failed {MAX_ATTEMPTS} attempts running: {message}"
                    )));
                }
                let delay = backoff(attempt);
                tracing::warn!(
                    "LLM attempt {attempt}/{MAX_ATTEMPTS} failed ({message}); retrying in {}s",
                    delay.as_secs()
                );
                observer.on_event(&SplitEvent::Note(format!(
                    "LLM attempt {attempt} failed — retrying in {}s",
                    delay.as_secs()
                )));
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// The wait after `failed` consecutive transient failures: the base
/// doubling — 1 s, 2 s, …
fn backoff(failed: usize) -> Duration {
    let exponent = u32::try_from(failed.saturating_sub(1)).unwrap_or(u32::MAX);
    BACKOFF_BASE * 2u32.saturating_pow(exponent)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::progress::NoopObserver;

    /// Canned-response mock: scripted answers, every history recorded.
    struct MockLlm {
        answers: VecDeque<Result<LlmChunking, LlmError>>,
        calls: Vec<Vec<Message>>,
    }

    impl MockLlm {
        fn new(answers: Vec<Result<LlmChunking, LlmError>>) -> Self {
            Self {
                answers: answers.into(),
                calls: Vec::new(),
            }
        }

        /// The history of the last call.
        fn last_call(&self) -> &[Message] {
            self.calls.last().map_or(&[], Vec::as_slice)
        }
    }

    // The mock body is synchronous by design; the trait shape dictates
    // `async`.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    impl LlmClient for MockLlm {
        async fn complete(&mut self, messages: &[Message]) -> Result<LlmChunking, LlmError> {
            self.calls.push(messages.to_vec());
            self.answers
                .pop_front()
                .expect("no canned answer left for the call")
        }
    }

    fn chunking() -> LlmChunking {
        LlmChunking {
            chunks: vec![LlmChunk {
                hunks: vec![0, 1],
                test_hunks: Vec::new(),
                title: "Do the thing".to_owned(),
            }],
        }
    }

    #[test]
    fn the_contract_shape_carries_test_markers() {
        let raw = r#"{"chunks": [{"hunks": [0, 1], "test_hunks": [1], "title": "Do the thing"}]}"#;
        let chunking: LlmChunking = serde_json::from_str(raw).expect("contract shape");
        assert_eq!(chunking.chunks[0].test_hunks, vec![1]);
    }

    #[tokio::test]
    async fn ask_sends_the_history_with_the_new_turn_last() {
        let mut client = MockLlm::new(vec![Ok(chunking())]);
        let mut conversation = vec![
            Message::User("Candidate 0\n  hunks:\n    #0 a.rs:1-1".to_owned()),
            Message::Assistant(r#"{"chunks":[]}"#.to_owned()),
        ];

        let result = ask(
            &mut conversation,
            "regroup please".to_owned(),
            &mut client,
            &NoopObserver,
        )
        .await
        .expect("ask");

        assert_eq!(result, chunking());
        // The call carried the whole history; the new turn went last.
        assert_eq!(
            client.last_call(),
            &[
                Message::User("Candidate 0\n  hunks:\n    #0 a.rs:1-1".to_owned()),
                Message::Assistant(r#"{"chunks":[]}"#.to_owned()),
                Message::User("regroup please".to_owned()),
            ]
        );
        // The conversation grew by the answer: the model reads its own
        // grouping back on the next turn.
        assert_eq!(conversation.len(), 4);
        assert_eq!(conversation[3], assistant_turn(&chunking()));
    }

    #[tokio::test(start_paused = true)]
    async fn transient_failures_retry_then_succeed() {
        let mut client = MockLlm::new(vec![
            Err(LlmError::Transient("429 too many requests".to_owned())),
            Ok(chunking()),
        ]);
        let mut conversation = Vec::new();

        let result = ask(
            &mut conversation,
            "group these".to_owned(),
            &mut client,
            &NoopObserver,
        )
        .await
        .expect("ask");

        assert_eq!(result, chunking());
        assert_eq!(client.calls.len(), 2);
        // A retry re-sends the same history — the failed turn is not
        // duplicated.
        assert_eq!(client.calls[0], client.calls[1]);
    }

    #[tokio::test(start_paused = true)]
    async fn exhausted_retries_surface_as_an_llm_error() {
        let mut client = MockLlm::new(vec![
            Err(LlmError::Transient("503 unavailable".to_owned())),
            Err(LlmError::Transient("503 unavailable".to_owned())),
            Err(LlmError::Transient("503 unavailable".to_owned())),
        ]);
        let mut conversation = Vec::new();

        let err = ask(
            &mut conversation,
            "group these".to_owned(),
            &mut client,
            &NoopObserver,
        )
        .await
        .expect_err("three failures must surface");
        match err {
            RediffError::Llm(message) => assert!(message.contains("3 attempts"), "{message}"),
            other => panic!("expected Llm, got {other:?}"),
        }
        assert_eq!(client.calls.len(), MAX_ATTEMPTS);
        // The failed turn stays in the conversation; no assistant turn
        // landed.
        assert_eq!(conversation.len(), 1);
    }

    #[tokio::test]
    async fn fatal_failures_do_not_retry() {
        let mut client = MockLlm::new(vec![Err(LlmError::Fatal(
            "the summaries do not fit the model's context window".to_owned(),
        ))]);
        let mut conversation = Vec::new();

        let err = ask(
            &mut conversation,
            "group these".to_owned(),
            &mut client,
            &NoopObserver,
        )
        .await
        .expect_err("fatal must surface");
        match err {
            RediffError::Llm(message) => assert!(message.contains("context window"), "{message}"),
            other => panic!("expected Llm, got {other:?}"),
        }
        assert_eq!(client.calls.len(), 1, "a fatal failure must not repeat");
    }

    #[test]
    fn backoff_doubles_per_failed_attempt() {
        assert_eq!(backoff(1), Duration::from_secs(1));
        assert_eq!(backoff(2), Duration::from_secs(2));
        assert_eq!(backoff(3), Duration::from_secs(4));
    }

    #[test]
    fn prompt_blocks_separate_with_blank_lines() {
        let prompt = build_prompt(&["a".to_owned(), "b".to_owned()]);
        assert_eq!(prompt, "a\n\nb");
    }

    #[test]
    fn the_assistant_turn_is_the_answer_in_its_own_format() {
        let turn = assistant_turn(&chunking());
        let Message::Assistant(text) = turn else {
            panic!("expected an assistant turn, got {turn:?}");
        };
        let back: LlmChunking = serde_json::from_str(&text).expect("the answer round-trips");
        assert_eq!(back, chunking());
    }
}
