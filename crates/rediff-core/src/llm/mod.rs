//! The LLM pass (PLAN.md §7 step 6, §9, §11): one targeted completion over
//! the per-hunk summaries — never raw diffs (§2) — whose structured answer
//! assigns every hunk to a chunk.
//!
//! The seam is the [`LlmClient`] trait (§13): tests drive canned responses
//! through it; [`rig`](rig) is the real implementation on `rig-core`. The
//! retry policy (§11) lives here, above the seam: transient failures
//! (429/5xx/network) get up to two retries with exponential backoff,
//! everything else fails the run at once.

pub mod rig;

use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::RediffError;

/// The LLM's answer (§9 output contract): chunk assignments. Structured
/// output enforces the shape at the provider, so prose is never parsed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LlmChunking {
    /// The proposed chunks, in the LLM's order — advisory only; structural
    /// validation (§9) has the final say.
    pub chunks: Vec<LlmChunk>,
}

/// One proposed chunk (§9): hunks, a title, and the test markers.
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
    /// filenames (§4).
    pub title: String,
}

/// The system preamble (§9): the goal, not "split this". The output shape is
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
a chunk in one sitting. Propose an order a reviewer can follow — structural \
validation has the final say.

Every hunk id must appear in exactly one chunk. Give each chunk a short \
title naming the change.

Tests belong with the functionality they test: a change's tests go in the \
same chunk as the code they verify, so a reviewer can see both together.

For each chunk, list in test_hunks the ids of its hunks that are test \
changes — tests, fixtures, snapshots — and leave test_hunks empty when the \
chunk changes no tests.";

/// The user-side prompt (§9 input): the per-hunk summary blocks, one per
/// candidate, separated by blank lines.
pub fn build_prompt(summaries: &[String]) -> String {
    summaries.join("\n\n")
}

/// Why an LLM call failed, classified for the retry policy (§11).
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

/// The seam the chunking pass drives (§13): one completion pass over one
/// prompt, the structured answer out. [`rig::RigClient`] is the real
/// implementation; tests drive canned responses through this trait.
// AFIT on purpose: the trait has one implementation family (rig plus the
// test mocks), and nothing requires `Send` on the futures it produces.
#[allow(async_fn_in_trait)]
pub trait LlmClient {
    async fn complete(&mut self, prompt: &str) -> Result<LlmChunking, LlmError>;
}

/// Attempt cap (§11): the first try plus two retries.
const MAX_ATTEMPTS: usize = 3;

/// Backoff base (§11): the wait doubles per failed attempt — 1 s, then 2 s.
const BACKOFF_BASE: Duration = Duration::from_secs(1);

/// The LLM pass (§7 step 6): build the prompt from the per-hunk summaries
/// and run one completion through the retry policy. An empty summary list
/// has nothing to group and skips the call entirely — mechanical-only diffs
/// never reach a provider.
pub async fn assign<C: LlmClient + ?Sized>(
    summaries: &[String],
    client: &mut C,
) -> Result<LlmChunking, RediffError> {
    if summaries.is_empty() {
        return Ok(LlmChunking { chunks: Vec::new() });
    }
    complete_with_retries(&build_prompt(summaries), client).await
}

/// One completion under the §11 retry policy: transient failures retry with
/// exponential backoff up to [`MAX_ATTEMPTS`]; fatal failures return at
/// once — repeating them cannot help. Shared by [`assign`] and the §9
/// re-prompt, so both passes carry the policy.
pub async fn complete_with_retries<C: LlmClient + ?Sized>(
    prompt: &str,
    client: &mut C,
) -> Result<LlmChunking, RediffError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match client.complete(prompt).await {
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
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// The wait after `failed` consecutive transient failures (§11): the base
/// doubling — 1 s, 2 s, …
fn backoff(failed: usize) -> Duration {
    let exponent = u32::try_from(failed.saturating_sub(1)).unwrap_or(u32::MAX);
    BACKOFF_BASE * 2u32.saturating_pow(exponent)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    /// Canned-response mock (§13): scripted answers, every prompt recorded.
    struct MockLlm {
        answers: VecDeque<Result<LlmChunking, LlmError>>,
        calls: Vec<String>,
    }

    impl MockLlm {
        fn new(answers: Vec<Result<LlmChunking, LlmError>>) -> Self {
            Self {
                answers: answers.into(),
                calls: Vec::new(),
            }
        }
    }

    // The mock body is synchronous by design; the trait shape dictates
    // `async`.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    impl LlmClient for MockLlm {
        async fn complete(&mut self, prompt: &str) -> Result<LlmChunking, LlmError> {
            self.calls.push(prompt.to_owned());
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
    async fn assign_sends_the_summaries_as_one_prompt() {
        let mut client = MockLlm::new(vec![Ok(chunking())]);
        let summaries = vec![
            "Candidate 0\n  hunks:\n    #0 a.rs:1-1".to_owned(),
            "Candidate 1".to_owned(),
        ];

        let result = assign(&summaries, &mut client).await.expect("assign");

        assert_eq!(result, chunking());
        assert_eq!(client.calls, vec![summaries.join("\n\n")]);
    }

    #[tokio::test]
    async fn empty_summaries_skip_the_call() {
        // Mechanical-only diffs have nothing to group (§7 step 3): no call.
        let mut client = MockLlm::new(Vec::new());

        let result = assign(&[], &mut client).await.expect("assign");

        assert_eq!(result, LlmChunking { chunks: Vec::new() });
        assert_eq!(client.calls, Vec::<String>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn transient_failures_retry_then_succeed() {
        let mut client = MockLlm::new(vec![
            Err(LlmError::Transient("429 too many requests".to_owned())),
            Ok(chunking()),
        ]);

        let result = assign(&["Candidate 0".to_owned()], &mut client)
            .await
            .expect("assign");

        assert_eq!(result, chunking());
        assert_eq!(client.calls.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn exhausted_retries_surface_as_an_llm_error() {
        let mut client = MockLlm::new(vec![
            Err(LlmError::Transient("503 unavailable".to_owned())),
            Err(LlmError::Transient("503 unavailable".to_owned())),
            Err(LlmError::Transient("503 unavailable".to_owned())),
        ]);

        let err = assign(&["Candidate 0".to_owned()], &mut client)
            .await
            .expect_err("three failures must surface");
        match err {
            RediffError::Llm(message) => assert!(message.contains("3 attempts"), "{message}"),
            other => panic!("expected Llm, got {other:?}"),
        }
        assert_eq!(client.calls.len(), MAX_ATTEMPTS);
    }

    #[tokio::test]
    async fn fatal_failures_do_not_retry() {
        let mut client = MockLlm::new(vec![Err(LlmError::Fatal(
            "the summaries do not fit the model's context window".to_owned(),
        ))]);

        let err = assign(&["Candidate 0".to_owned()], &mut client)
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
}
