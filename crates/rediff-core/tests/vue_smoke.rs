//! End-to-end smoke test against a real `@vue/language-server`.
//!
//! The server is an npm package, not something on `PATH`: point
//! `VUE_LANGUAGE_SERVER_BIN` at its `vue-language-server.js` bin file
//! (e.g. `.../node_modules/@vue/language-server/bin/`), or let the
//! desktop's auto-download install it once and take the path from
//! `<cache>/rediff-desktop/lsp/npm/node_modules/@vue/language-server/`.
//! Ignored by default so machines without it stay green:
//!
//! ```text
//! VUE_LANGUAGE_SERVER_BIN=/path/to/vue-language-server.js \
//!   cargo test -p rediff-core --test vue_smoke -- --ignored
//! ```
//!
//! The test earns its keep on the tsserver round-trip: the server blocks
//! every query until the client answers its `tsserver/request`
//! notifications, so without rediff's null responder the definitions come
//! back empty after a request timeout instead of listing the SFC's
//! symbols.

use std::{collections::HashMap, time::Instant};

use rediff_core::{
    LSPClient,
    config::{LSPConfig, LspTimeouts},
};

fn vue_client(bin: &str, project: &std::path::Path) -> LSPClient {
    let config: HashMap<String, LSPConfig> = [(
        "vue-language-server".to_string(),
        LSPConfig {
            // `--stdio` is not optional: the server refuses to start without it.
            cmd: vec!["node".to_string(), bin.to_string(), "--stdio".to_string()],
            file_extensions: vec!["vue".to_string()],
            root_markers: vec!["package.json".to_string()],
            language_ids: HashMap::new(),
        },
    )]
    .into();
    let timeouts = LspTimeouts {
        startup_secs: 30.0,
        request_secs: 10.0,
    };
    LSPClient::new(config, timeouts, project)
}

#[tokio::test]
#[ignore = "requires @vue/language-server; set VUE_LANGUAGE_SERVER_BIN"]
async fn definitions_list_the_sfc_symbols() {
    let Ok(bin) = std::env::var("VUE_LANGUAGE_SERVER_BIN") else {
        eprintln!("skipping: VUE_LANGUAGE_SERVER_BIN is not set");
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("package.json"),
        "{\"name\":\"smoke\",\"version\":\"1.0.0\"}",
    )
    .unwrap();
    let component = dir.path().join("src/Component.vue");
    std::fs::create_dir_all(component.parent().unwrap()).unwrap();
    std::fs::write(
        &component,
        "<template>\n  <div>{{ msg }}</div>\n</template>\n\n<script setup lang=\"ts\">\nconst msg: string = \"hello\";\n</script>\n",
    )
    .unwrap();

    let mut client = vue_client(&bin, dir.path());
    let started = Instant::now();
    let definitions = client
        .definitions_in_file(component.as_path(), None)
        .await
        .unwrap();
    // A deadlocked server answers empty only after the full request
    // timeout; a live one is done in a fraction of a second.
    assert!(
        started.elapsed().as_secs() < 10,
        "the query took {:?} — the tsserver round-trip was not answered",
        started.elapsed()
    );
    let names: Vec<_> = definitions
        .iter()
        .filter_map(|d| d.name.as_deref())
        .collect();
    assert!(names.contains(&"template"), "got {names:?}");
    assert!(names.contains(&"msg"), "got {names:?}");

    client.shutdown().await;
}
