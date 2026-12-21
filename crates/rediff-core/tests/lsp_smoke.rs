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

/// Taplo advertises `documentSymbol` but never answers it: it first
/// asks the client for `workspace/configuration`, which lsp-bridge
/// drops. The client must bound that damage — unsupported queries
/// are skipped from the capabilities, and a timed-out server is
/// blacklisted so the second file does not stall again.
#[tokio::test]
#[ignore = "requires taplo on PATH"]
async fn taplo_queries_are_bounded_by_capabilities_and_timeout_blacklist() {
    let _ = tracing_subscriber::fmt().with_env_filter("warn").try_init();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.toml"), "[package]\nname = \"a\"\n").unwrap();
    std::fs::write(dir.path().join("b.toml"), "[package]\nname = \"b\"\n").unwrap();
    let config: HashMap<String, LSPConfig> = [(
        "taplo".to_string(),
        LSPConfig {
            cmd: vec!["taplo".to_string(), "lsp".to_string(), "stdio".to_string()],
            file_extensions: vec!["toml".to_string()],
            root_markers: vec![".git".to_string()],
            language_ids: HashMap::new(),
        },
    )]
    .into();
    // The deadlocked server's stall costs a fraction of a second
    // instead of the 10-second default: the query times out just the
    // same, only faster.
    let timeouts = LspTimeouts {
        startup_secs: 5.0,
        request_secs: 0.2,
    };
    let mut client = LSPClient::new(config, timeouts, dir.path());

    // Definition and references are not advertised at all: instant
    // empties, no request sent.
    let start = std::time::Instant::now();
    assert!(
        client
            .go_to_definition(
                &dir.path().join("a.toml"),
                Position {
                    line: 0,
                    character: 1
                },
                None,
            )
            .await
            .unwrap()
            .is_empty(),
        "definition support is not advertised: no results, no request"
    );
    assert!(
        client
            .find_references(
                &dir.path().join("a.toml"),
                Position {
                    line: 0,
                    character: 1
                },
                None,
            )
            .await
            .unwrap()
            .is_empty(),
        "reference support is not advertised: no results, no request"
    );
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "unsupported queries must not wait: {:?}",
        start.elapsed()
    );

    // The first documentSymbol query pays one request timeout…
    let _ = client
        .definitions_in_file(&dir.path().join("a.toml"), None)
        .await;
    // …the second file is blacklisted and returns at once.
    let start = std::time::Instant::now();
    assert!(
        client
            .definitions_in_file(&dir.path().join("b.toml"), None)
            .await
            .unwrap()
            .is_empty(),
        "the blacklisted server answers empty without a new request"
    );
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "blacklisted server must not stall again: {:?}",
        start.elapsed()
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
