//! End-to-end smoke tests against a real language server.
//!
//! These require `rust-analyzer` on `PATH` and are ignored by default so
//! machines without it stay green:
//!
//! ```text
//! cargo test -p rediff-core -- --ignored
//! ```

use std::{collections::HashMap, path::PathBuf};

use lsp_types::Position;
use rediff_core::{
    LSPClient,
    config::{LSPConfig, LspTimeouts},
    observer::{SplitEvent, SplitObserver},
};

/// Collects [`SplitEvent`]s for assertions.
#[derive(Default)]
struct EventRecorder(std::sync::Mutex<Vec<SplitEvent>>);

impl SplitObserver for EventRecorder {
    fn on_event(&self, event: &SplitEvent) {
        self.0.lock().unwrap().push(event.clone());
    }
}

/// Build a throwaway Cargo project with two source files sharing one root.
fn scratch_project() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"smoke\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();

    let main_rs = dir.path().join("src/main.rs");
    std::fs::write(
        &main_rs,
        "fn helper(x: i32) -> i32 {\n    x + 1\n}\n\nfn main() {\n    println!(\"{}\", helper(1));\n}\n",
    )
    .unwrap();

    let lib_rs = dir.path().join("src/lib.rs");
    std::fs::write(&lib_rs, "pub fn other() -> i32 {\n    42\n}\n").unwrap();

    (dir, main_rs, lib_rs)
}

fn rust_analyzer_client(project: &std::path::Path) -> LSPClient {
    let config: HashMap<String, LSPConfig> = [(
        "rust-analyzer".to_string(),
        LSPConfig {
            cmd: vec!["rust-analyzer".to_string()],
            file_extensions: vec!["rs".to_string()],
            root_markers: vec!["Cargo.toml".to_string()],
            language_ids: [("rs".to_string(), "rust".to_string())].into(),
        },
    )]
    .into();
    // Bounded but generous: go-to-definition and references need the
    // server's analyzed crate graph, so a sub-second request timeout
    // would only make the suite flaky.
    let timeouts = LspTimeouts {
        startup_secs: 10.0,
        request_secs: 5.0,
    };
    LSPClient::new(config, timeouts, project)
}

/// The warmup starts the server and waits for its index, so the first
/// definition query — which without it can land on a server still
/// loading and come back empty — is answered right away.
#[tokio::test]
#[ignore = "requires rust-analyzer on PATH"]
async fn prewarm_warms_the_server_for_an_immediate_answer() {
    let (_dir, main_rs, _lib_rs) = scratch_project();
    let mut client = rust_analyzer_client(&main_rs);

    client.prewarm(&[main_rs.as_path()], None).await;
    let definitions = client
        .go_to_definition(
            main_rs.as_path(),
            Position {
                line: 0,
                character: 3,
            },
            None,
        )
        .await
        .unwrap();
    assert!(
        !definitions.is_empty(),
        "the first query after a warmup must reach an indexed server"
    );
}

#[tokio::test]
#[ignore = "requires rust-analyzer on PATH"]
async fn definitions_in_file_reuses_one_server_across_files() {
    let (_dir, main_rs, lib_rs) = scratch_project();
    let mut client = rust_analyzer_client(&main_rs);
    let recorder = EventRecorder::default();

    // Both files live under the same `Cargo.toml` root, so one server serves
    // both — the second round must also reuse that cached connection.
    for _ in 0..2 {
        let main_definitions = client
            .definitions_in_file(&main_rs, Some(&recorder))
            .await
            .unwrap();
        assert!(
            main_definitions
                .iter()
                .any(|d| d.name.as_deref() == Some("helper")),
            "expected `helper` in {main_definitions:?}"
        );
        assert!(
            main_definitions
                .iter()
                .any(|d| d.name.as_deref() == Some("main")),
            "expected `main` in {main_definitions:?}"
        );

        let lib_definitions = client.definitions_in_file(&lib_rs, None).await.unwrap();
        assert!(
            lib_definitions
                .iter()
                .any(|d| d.name.as_deref() == Some("other")),
            "expected `other` in {lib_definitions:?}"
        );
    }

    // One server process serves both rounds: exactly one startup event,
    // even though every round re-queries it.
    let started = recorder
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|event| matches!(event, SplitEvent::LSPServerStarted { .. }))
        .count();
    assert_eq!(started, 1, "expected exactly one LSPServerStarted event");

    client.shutdown().await;
}

#[tokio::test]
#[ignore = "requires rust-analyzer on PATH"]
async fn resolves_definition_at_position() {
    let _ = tracing_subscriber::fmt().with_env_filter("warn").try_init();
    let (_dir, main_rs, _lib_rs) = scratch_project();
    let mut client = rust_analyzer_client(&main_rs);

    // The `helper` call site inside `main` (zero-based line 5).
    let call_site = Position {
        line: 5,
        character: 20,
    };

    // Go-to-definition needs the server's analyzed crate graph, which lands
    // shortly after the document is opened; give it a moment first.
    client.definitions_in_file(&main_rs, None).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let definitions = client
        .go_to_definition(&main_rs, call_site, None)
        .await
        .unwrap();

    assert_eq!(definitions.len(), 1, "got {definitions:?}");
    let definition = &definitions[0];
    assert_eq!(definition.server, "rust-analyzer");
    // The definition must point back at `fn helper` on line 0.
    assert_eq!(definition.range.start.line, 0);
    assert_eq!(definition.range.start.character, 3); // column of `helper`

    client.shutdown().await;
}

/// The old side of a renamed file must not leave a document open at the
/// path the rename moved away from. rust-analyzer resolves `mod lsp;` to
/// an open `src/lsp.rs` document before the on-disk `src/lsp/mod.rs`, so
/// a stale old-revision document sitting at the old path orphans every
/// symbol inside the real module — definitions and references come back
/// empty forever. `definitions_in_content` closes the document again when
/// the path is gone from disk, keeping the real module resolvable.
#[tokio::test]
#[ignore = "requires rust-analyzer on PATH"]
async fn old_side_text_at_a_renamed_away_path_does_not_shadow_the_module() {
    let _ = tracing_subscriber::fmt().with_env_filter("warn").try_init();
    let dir = tempfile::tempdir().unwrap();
    // The post-rename layout: `lsp` is a directory module.
    std::fs::create_dir_all(dir.path().join("src/lsp")).unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"smoke\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), "pub mod lsp;\n").unwrap();
    std::fs::write(
        dir.path().join("src/lsp/mod.rs"),
        "pub mod client;\npub use client::Widget;\n",
    )
    .unwrap();
    let client_rs = dir.path().join("src/lsp/client.rs");
    std::fs::write(
        &client_rs,
        "pub struct Widget;\n\nimpl Widget {\n    pub fn build() -> Widget {\n        Widget\n    }\n}\n",
    )
    .unwrap();

    let mut client = rust_analyzer_client(dir.path());

    // The old side of the rename: `src/lsp.rs` was the module before it
    // became `src/lsp/mod.rs`, so the path no longer exists on disk. Hand
    // it the old revision's text — the client must not leave it open.
    let renamed_away = dir.path().join("src/lsp.rs");
    client
        .definitions_in_content(&renamed_away, "pub struct Widget;\n", None)
        .await
        .unwrap();

    // Now open the real module and give rust-analyzer a moment to index.
    client.definitions_in_file(&client_rs, None).await.unwrap();

    // The `Widget` return type inside `build` (zero-based line 3) must
    // resolve to the `pub struct Widget` declared on line 0. Poll rather
    // than sleep a fixed beat: the point of the test is that the phantom
    // document does not *permanently* poison the answer, and a fresh
    // project's index lands at its own pace.
    let target = Position {
        line: 3,
        character: 24,
    };
    let mut definitions = Vec::new();
    for _ in 0..60 {
        definitions = client
            .go_to_definition(&client_rs, target, None)
            .await
            .unwrap();
        if !definitions.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert!(
        !definitions.is_empty(),
        "the phantom old-side document must not shadow the real `lsp` module"
    );
    assert_eq!(
        definitions[0].range.start.line, 0,
        "the definition must point back at `pub struct Widget`: {definitions:?}"
    );

    client.shutdown().await;
}

#[tokio::test]
#[ignore = "requires rust-analyzer on PATH"]
async fn finds_references_to_a_symbol() {
    let _ = tracing_subscriber::fmt().with_env_filter("warn").try_init();
    let (_dir, main_rs, _lib_rs) = scratch_project();
    let mut client = rust_analyzer_client(&main_rs);

    // Open the document and give rust-analyzer a moment to analyze it.
    client.definitions_in_file(&main_rs, None).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    // The `helper` call site inside `main` (zero-based line 5) — the only
    // reference in this project, and the declaration is not counted.
    let call_site = Position {
        line: 5,
        character: 20,
    };
    let references = client
        .find_references(&main_rs, call_site, None)
        .await
        .unwrap();

    assert_eq!(references.len(), 1, "got {references:?}");
    // The reference is the call site itself, at the column of `helper`.
    assert_eq!(references[0].range.start.line, 5);
    assert_eq!(references[0].range.start.character, 19);

    client.shutdown().await;
}
