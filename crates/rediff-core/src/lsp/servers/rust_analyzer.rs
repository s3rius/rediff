//! What rediff knows about rust-analyzer beyond the generic client.
//!
//! Its cargo front end — build scripts, proc macros, `cargo metadata`
//! — writes artifacts into the target directory the environment
//! names, so a review points it at the checkout's own `target` and
//! reuses whatever the user's builds already warmed there instead of
//! starting cold in the review tree.
//!
//! It answers analysis queries with an empty result while its project
//! index is still loading — the query itself succeeds, it just says
//! nothing, which a caller that asks once reads as "no definition
//! here". The index has no signal of its own in the protocol (the
//! server only sends diagnostics as it goes), so readiness is probed:
//! ask the file's first symbol's name as a `workspace/symbol` query —
//! only the loaded index can answer it — and wait until the answer
//! stops being empty.

use std::{future::Future, path::Path, pin::Pin, sync::Arc, time::Duration};

use lsp_bridge::LspServer;
use tokio::sync::RwLock;

use crate::lsp::{
    client::file_uri,
    traits::{ServerAdapter, ServerContext},
};

/// How long the probe waits for the index before giving up and
/// letting the caller through — a review must not hang on a server
/// that never gets there.
const WARMUP_TIMEOUT: Duration = Duration::from_secs(60);
/// One probe request's own patience: a server busy indexing may not
/// answer within it, which is a "not yet", not a failure.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// The pause between probes — an index does not arrive between
/// microseconds.
const PROBE_DELAY: Duration = Duration::from_millis(500);
/// How many clean-but-symbol-less rounds convince the probe the file
/// defines nothing to ask about, as against a server not there yet.
const SYMBOLLESS_ROUNDS: usize = 3;

pub struct RustAnalyzer;

impl ServerAdapter for RustAnalyzer {
    /// `CARGO_TARGET_DIR` names the checkout's `target`: the review
    /// tree never carries built artifacts, and the cargo front end
    /// writes build-script and proc-macro outputs, metadata and
    /// incremental state wherever the environment points. Sharing the
    /// checkout's directory lets a review reuse what the user's own
    /// builds warmed — registry dependencies come from the same
    /// `~/.cargo` either way, so their artifacts hit — while cargo's
    /// fingerprints keep the sharing honest: packages whose inputs
    /// differ still rebuild. Without a checkout, the server keeps
    /// whatever the inherited environment carries.
    fn environment(&self, cx: &ServerContext<'_>) -> Vec<(String, String)> {
        let Some(checkout) = cx.checkout else {
            return Vec::new();
        };
        vec![(
            "CARGO_TARGET_DIR".to_string(),
            checkout.join("target").to_string_lossy().into_owned(),
        )]
    }

    fn wait_ready<'a>(
        &'a self,
        server: &'a Arc<RwLock<LspServer>>,
        file: &'a Path,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            // The client synced `file` before asking, so the server
            // holds its text. Readiness is the file's first symbol
            // name answering a `workspace/symbol` query: only the
            // loaded index can answer it. Everything short of that —
            // a server still starting that reports no symbols yet, an
            // index still building, a probe that times out or errors
            // — is a "not yet", and the loop asks again until the
            // deadline.
            let started = std::time::Instant::now();
            let Ok(uri) = file_uri(file) else {
                return;
            };
            let uri = uri.as_str().to_string();
            let mut symbolless = 0;
            let probe = async {
                loop {
                    // The symbols are fetched fresh each round: a
                    // server milliseconds into its start answers
                    // nothing about a file it has not attached yet.
                    let symbols = tokio::time::timeout(
                        PROBE_TIMEOUT,
                        server.read().await.request(
                            "textDocument/documentSymbol".to_string(),
                            Some(serde_json::json!({ "textDocument": { "uri": uri } })),
                        ),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok);
                    let Some(name) = symbols.as_ref().and_then(first_name) else {
                        // A clean but symbol-less answer counts toward
                        // the file defining nothing; a failing one is
                        // the server not being there yet.
                        if symbols.is_some() {
                            symbolless += 1;
                            if symbolless >= SYMBOLLESS_ROUNDS {
                                tracing::info!(
                                    "rust-analyzer: no symbols to probe on {} — treating the server as ready",
                                    file.display()
                                );
                                return;
                            }
                        }
                        tokio::time::sleep(PROBE_DELAY).await;
                        continue;
                    };
                    let answer = tokio::time::timeout(
                        PROBE_TIMEOUT,
                        server.read().await.request(
                            "workspace/symbol".to_string(),
                            Some(serde_json::json!({ "query": name })),
                        ),
                    )
                    .await;
                    match answer.ok().and_then(Result::ok) {
                        Some(value) if answered(&value) => {
                            tracing::info!(
                                "rust-analyzer ready: the workspace-symbol probe for {name:?} on {} answered after {:.1}s",
                                file.display(),
                                started.elapsed().as_secs_f64(),
                            );
                            return;
                        }
                        _ => tokio::time::sleep(PROBE_DELAY).await,
                    }
                }
            };
            // The deadline drops the probe when the index never
            // arrives; the caller proceeds with the server as it is.
            if tokio::time::timeout(WARMUP_TIMEOUT, probe).await.is_err() {
                tracing::warn!(
                    "rust-analyzer did not get ready for {} within {}s — analysis queries may answer empty while the index loads",
                    file.display(),
                    WARMUP_TIMEOUT.as_secs(),
                );
            }
        })
    }
}

/// The name of the first symbol a `documentSymbol` answer reports —
/// the `workspace/symbol` query the readiness probe asks. Both shapes
/// a server may answer with carry the name at the top level: the
/// nested `DocumentSymbol`, and the flat `SymbolInformation` a server
/// answers with when the client advertised no hierarchical document
/// symbols — so the server's choice of shape does not matter here.
/// `None` when no symbol carries a name to ask about.
fn first_name(result: &serde_json::Value) -> Option<&str> {
    result
        .as_array()?
        .iter()
        .find_map(|symbol| symbol.get("name").and_then(serde_json::Value::as_str))
}

/// Whether a definition answer says something: not `null`, not an
/// empty list. A single location or link is an answer.
fn answered(value: &serde_json::Value) -> bool {
    !value.is_null() && !value.as_array().is_some_and(Vec::is_empty)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cargo artifacts ride the checkout's target directory —
    /// whether or not it exists yet, cargo creates what it misses —
    /// and the anchor plays no part: one target sits at the root.
    /// Without a checkout there is nothing to point at, and the
    /// server keeps its inherited environment.
    #[test]
    fn environment_points_cargo_at_the_checkout_target_dir() {
        let dir = tempfile::tempdir().unwrap();
        let context = ServerContext {
            checkout: Some(dir.path()),
            anchor: Path::new("crates/rediff-core"),
        };
        assert_eq!(
            RustAnalyzer.environment(&context),
            vec![(
                "CARGO_TARGET_DIR".to_string(),
                dir.path().join("target").to_string_lossy().into_owned()
            )]
        );

        let context = ServerContext {
            checkout: None,
            anchor: Path::new(""),
        };
        assert_eq!(RustAnalyzer.environment(&context), Vec::new());
    }

    #[test]
    fn first_name_reads_both_answer_shapes() {
        // Nested: `DocumentSymbol` entries.
        let nested = serde_json::json!([
            {
                "name": "helper",
                "kind": 12,
                "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 2, "character": 1 } },
                "selectionRange": { "start": { "line": 0, "character": 3 }, "end": { "line": 0, "character": 9 } }
            }
        ]);
        assert_eq!(first_name(&nested), Some("helper"));

        // Flat: the `SymbolInformation` shape a server answers with
        // when the client advertised no hierarchical document symbols
        // — the name sits at the top level just the same.
        let flat = serde_json::json!([
            {
                "deprecated": false,
                "kind": 14,
                "location": {
                    "uri": "file:///a.rs",
                    "range": { "start": { "line": 31, "character": 0 }, "end": { "line": 33, "character": 57 } }
                },
                "name": "RETRY_DELAY",
                "tags": []
            }
        ]);
        assert_eq!(first_name(&flat), Some("RETRY_DELAY"));
    }

    #[test]
    fn first_name_is_nothing_without_a_nameable_symbol() {
        assert_eq!(first_name(&serde_json::json!([])), None);
        assert_eq!(first_name(&serde_json::Value::Null), None);
        // A symbol without a name is walked past.
        assert_eq!(first_name(&serde_json::json!([{ "kind": 14 }])), None);
    }

    #[test]
    fn answered_separates_silence_from_answers() {
        assert!(!answered(&serde_json::Value::Null));
        assert!(!answered(&serde_json::json!([])));
        assert!(answered(&serde_json::json!({
            "uri": "file:///a.rs",
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }
        })));
        assert!(answered(&serde_json::json!([{
            "uri": "file:///a.rs",
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }
        }])));
    }
}
