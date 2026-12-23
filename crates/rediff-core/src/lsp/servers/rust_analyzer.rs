//! What rediff knows about rust-analyzer beyond the generic client.
//!
//! Its cargo front end — build scripts, proc macros, `cargo metadata`
//! — writes artifacts into the target directory the environment
//! names, so a review points it at the checkout's `target` serving
//! the root the server was started on — a monorepo app's own, or a
//! cargo workspace above it — and reuses whatever the user's builds
//! already warmed there instead of starting cold in the review tree.
//!
//! It answers analysis queries with an empty result while its project
//! index is still loading — the query itself succeeds, it just says
//! nothing, which a caller that asks once reads as "no definition
//! here". The index has no signal of its own in the protocol (the
//! server only sends diagnostics as it goes), so readiness is probed:
//! ask the file's first symbol's name as a `workspace/symbol` query —
//! only the loaded index can answer it — and wait until the answer
//! stops being empty.

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
};

use crate::{
    config::LspWarmup,
    lsp::{
        client::file_uri,
        process::LspProcess,
        traits::{ServerAdapter, ServerContext},
    },
};

pub struct RustAnalyzer;

impl ServerAdapter for RustAnalyzer {
    /// `CARGO_TARGET_DIR` names the checkout's `target` serving the
    /// server's root: the review tree never carries built artifacts,
    /// and the cargo front end writes build-script and proc-macro
    /// outputs, metadata and incremental state wherever the
    /// environment points. Pointing it at the checkout's directory
    /// lets a review reuse what the user's own builds warmed —
    /// registry dependencies come from the same `~/.cargo` either
    /// way, so their artifacts hit — while cargo's fingerprints keep
    /// the sharing honest: packages whose inputs differ still
    /// rebuild. The root the server was started on decides *which*
    /// `target`: a monorepo keeps one per app, so the anchor maps
    /// the root onto the checkout the same way the Python `ty`
    /// adapter maps its virtualenv — see [`checkout_target`].
    /// Without a checkout, the server keeps whatever the inherited
    /// environment carries.
    fn environment(&self, cx: &ServerContext<'_>) -> Vec<(String, String)> {
        let Some(target) = checkout_target(cx) else {
            return Vec::new();
        };
        vec![(
            "CARGO_TARGET_DIR".to_string(),
            target.to_string_lossy().into_owned(),
        )]
    }

    fn wait_ready<'a>(
        &'a self,
        process: &'a LspProcess,
        file: &'a Path,
        warmup: &'a LspWarmup,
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
                    let symbols =
                        tokio::time::timeout(warmup.probe_timeout(), process.document_symbol(&uri))
                            .await
                            .ok()
                            .and_then(Result::ok);
                    let Some(name) = symbols.as_ref().and_then(first_name) else {
                        // A clean but symbol-less answer counts toward
                        // the file defining nothing; a failing one is
                        // the server not being there yet.
                        if symbols.is_some() {
                            symbolless += 1;
                            if symbolless >= warmup.symbolless_rounds() {
                                tracing::debug!(
                                    "rust-analyzer: no symbols to probe on {} — treating the server as ready",
                                    file.display()
                                );
                                return;
                            }
                        }
                        tokio::time::sleep(warmup.probe_delay()).await;
                        continue;
                    };
                    let answer = tokio::time::timeout(
                        warmup.probe_timeout(),
                        process.workspace_symbol(name),
                    )
                    .await;
                    match answer.ok().and_then(Result::ok) {
                        Some(value) if answered(&value) => {
                            tracing::debug!(
                                "rust-analyzer ready: the workspace-symbol probe for {name:?} on {} answered after {:.1}s",
                                file.display(),
                                started.elapsed().as_secs_f64(),
                            );
                            return;
                        }
                        _ => tokio::time::sleep(warmup.probe_delay()).await,
                    }
                }
            };
            // The deadline drops the probe when the index never
            // arrives; the caller proceeds with the server as it is.
            if tokio::time::timeout(warmup.timeout(), probe).await.is_err() {
                tracing::warn!(
                    "rust-analyzer did not get ready for {} within {}s — analysis queries may answer empty while the index loads",
                    file.display(),
                    warmup.timeout().as_secs(),
                );
            }
        })
    }
}

/// The checkout's `target` directory serving the server's root, as a
/// `CARGO_TARGET_DIR` value — `None` when no checkout is known.
///
/// The walk starts at the server's root mirrored onto the checkout
/// ([`ServerContext::root_in_checkout`]) and climbs toward the
/// checkout root for the closest existing `target`. The climb is not
/// belt-and-braces: the root the server was started on is the
/// innermost directory holding a `Cargo.toml`, and every crate of a
/// cargo workspace carries one — so that root is typically a
/// *member* crate, while cargo writes the workspace's artifacts to
/// the workspace root's `target`, above it. Pointing at the member's
/// own `target` instead would miss the artifacts the user's builds
/// warmed — every review rebuilding build scripts and proc macros
/// from scratch — and leave a stray `target/` in the checkout; the
/// climb finds the real one once the user has built. Nothing built
/// anywhere along the walk means the rooted directory is what cargo
/// would create — cargo creates what it misses, and the directory
/// outlives the review tree, so later reviews warm from it. The walk
/// stops at the checkout — nothing above is the review tree's
/// business.
fn checkout_target(cx: &ServerContext<'_>) -> Option<PathBuf> {
    let checkout = cx.checkout?;
    let rooted = cx.root_in_checkout()?;
    let mut directory = rooted.clone();
    loop {
        let target = directory.join("target");
        if target.is_dir() {
            return Some(target);
        }
        let Some(parent) = directory
            .parent()
            .filter(|parent| parent.starts_with(checkout))
        else {
            break;
        };
        directory = parent.to_path_buf();
    }
    Some(rooted.join("target"))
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

    /// The cargo artifacts ride the checkout's `target` serving the
    /// server's root: the one closest to the anchor walking up — a
    /// monorepo app's own, or the cargo workspace above it — and the
    /// rooted one when nothing has been built yet, which cargo
    /// creates on demand. An empty anchor is the checkout root
    /// itself. Without a checkout there is nothing to point at, and
    /// the server keeps its inherited environment.
    #[test]
    fn environment_points_cargo_at_the_checkout_target_dir() {
        let env_of = |checkout: Option<&Path>, anchor: &Path| {
            RustAnalyzer
                .environment(&ServerContext { checkout, anchor })
                .first()
                .map(|(_, value)| PathBuf::from(value))
        };

        // No checkout: nothing to name wherever the anchor sits.
        assert_eq!(env_of(None, Path::new("backend")), None);

        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path();
        // The root workspace and the backend app have been built;
        // the frontend app has not.
        std::fs::create_dir_all(checkout.join("target")).unwrap();
        std::fs::create_dir_all(checkout.join("backend/target")).unwrap();

        // A plain project rooted at the checkout: its root target
        // serves.
        assert_eq!(
            env_of(Some(checkout), Path::new("")),
            Some(checkout.join("target"))
        );

        // The monorepo app's own target wins — and so does a member
        // crate deeper inside it: the walk up reaches the workspace's
        // target, the one the user's builds warm.
        assert_eq!(
            env_of(Some(checkout), Path::new("backend")),
            Some(checkout.join("backend/target"))
        );
        assert_eq!(
            env_of(Some(checkout), Path::new("backend/apps/api")),
            Some(checkout.join("backend/target"))
        );

        // An unbuilt app falls back to the walk up: the root
        // workspace's target serves it until its own exists.
        assert_eq!(
            env_of(Some(checkout), Path::new("frontend")),
            Some(checkout.join("target"))
        );

        // Nothing built anywhere: the rooted directory is what cargo
        // creates, and the anchor still decides where it sits.
        let fresh = tempfile::tempdir().unwrap();
        assert_eq!(
            env_of(Some(fresh.path()), Path::new("backend")),
            Some(fresh.path().join("backend/target"))
        );
        assert_eq!(
            env_of(Some(fresh.path()), Path::new("")),
            Some(fresh.path().join("target"))
        );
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
