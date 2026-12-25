use std::{
    collections::HashMap,
    ffi::OsStr,
    future::Future,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use lsp_types::{
    DocumentSymbol, GotoDefinitionResponse, Hover, Location, Position, ServerCapabilities,
    SymbolInformation, SymbolTag, Uri,
};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use super::{
    definitions::Definition,
    hover::HoverDocs,
    process::{LspProcess, LspProcessConfig},
    servers::{pyrefly::Pyrefly, rust_analyzer::RustAnalyzer, vue::Vue},
    traits::{ServerAdapter, ServerContext},
};
use crate::{
    RediffError,
    config::{LSPConfig, LspTimeouts, LspWarmup},
    error::RediffResult,
    observer::{self, SplitEvent, SplitObserver},
};

/// A started server process's identifier: `"<config name>-<n>"`, unique
/// per start so a restarted server is never confused with its predecessor.
type ServerId = String;

/// Pause between attempts when a server answers `ContentModified` — the
/// document is still settling after a sync.
const RETRY_DELAY: Duration = Duration::from_millis(250);
/// How many attempts a query gets before giving up on `ContentModified`.
const QUERY_ATTEMPTS: usize = 3;

/// Collects definitions from files by talking to language servers through
/// [`LspProcess`].
///
/// One server process is kept per `(server name, root)` pair and shared by
/// every file that maps to it; see [`LSPClient::definitions_in_file`],
/// [`LSPClient::go_to_definition`] and [`LSPClient::find_references`].
pub struct LSPClient {
    project: PathBuf,
    /// The user's checkout the review tree was materialized from, when
    /// the caller knows it: what each server's root maps onto the
    /// checkout is resolved from there — the virtualenv closest to a
    /// Python server's root rides as `VIRTUAL_ENV`, rust-analyzer's
    /// cargo `target` as `CARGO_TARGET_DIR` — so servers resolve the
    /// project's dependencies and build artifacts from the checkout
    /// instead of the review tree.
    checkout: Option<PathBuf>,
    config: HashMap<String, LSPConfig>,
    /// Timeouts every started server gets; see [`LspTimeouts`].
    timeouts: LspTimeouts,
    /// Timings of the readiness probe the warmup runs; see
    /// [`LspWarmup`]. Set through [`Self::set_warmup`], default until then.
    warmup: LspWarmup,
    /// The running server processes, by id.
    processes: HashMap<ServerId, Arc<LspProcess>>,
    /// Started servers, keyed by (server name, root).
    servers: HashMap<(String, PathBuf), ServerId>,
    /// Capabilities reported by each started server, fetched once
    /// after startup. Queries the server does not advertise are
    /// skipped instead of sent into the timeout hole.
    capabilities: HashMap<ServerId, ServerCapabilities>,
    /// SHA-256 of the text last synced, per (server, document) — unchanged
    /// files are never pushed to a server twice.
    doc_states: HashMap<(ServerId, Uri), Vec<u8>>,
    /// The responder tasks of the started servers — server-specific
    /// round-trips the generic plumbing cannot answer itself (the
    /// tsserver one for now). Each holds its server alive, so both
    /// [`LSPClient::shutdown`] and the drop abort them alongside the
    /// servers they answer for.
    responders: Vec<tokio::task::JoinHandle<()>>,
    next_server_id: usize,
}

impl LSPClient {
    #[must_use]
    pub fn new(config: HashMap<String, LSPConfig>, timeouts: LspTimeouts, project: &Path) -> Self {
        Self {
            config,
            timeouts,
            warmup: LspWarmup::default(),
            processes: HashMap::new(),
            servers: HashMap::new(),
            capabilities: HashMap::new(),
            doc_states: HashMap::new(),
            responders: Vec::new(),
            project: project.to_path_buf(),
            checkout: None,
            next_server_id: 0,
        }
    }

    /// The user's checkout the review tree was materialized from, when
    /// one was set through [`Self::set_checkout`].
    #[must_use]
    pub fn checkout(&self) -> Option<&Path> {
        self.checkout.as_deref()
    }

    /// Point the servers started from here at `checkout`: every server
    /// with an adapter is spawned with the environment that adapter
    /// names for it, resolved from where the server roots mirrored
    /// onto the checkout — `pyrefly`, for one, gets `VIRTUAL_ENV`
    /// pointing at the virtualenv closest to its root, rust-analyzer
    /// `CARGO_TARGET_DIR` at the cargo `target` serving its — so
    /// dependency resolution, build-artifact reuse, and the library
    /// docs they feed come from the checkout's environment instead of
    /// whatever the review tree's own discovery finds. `None` leaves
    /// the servers to their own environment discovery.
    pub fn set_checkout(&mut self, checkout: Option<PathBuf>) {
        self.checkout = checkout;
    }

    /// Set the timings the warmup's readiness probe waits by — its
    /// deadline, per-probe timeout, and inter-probe pause. Until one is
    /// set the probe stands at [`LspWarmup::default`], the same values
    /// rediff has always used.
    pub const fn set_warmup(&mut self, warmup: LspWarmup) {
        self.warmup = warmup;
    }

    /// Start every server the `files` need and wait until each is
    /// ready to answer analysis queries — the warmup a review runs
    /// before its first question. A server that answers analysis
    /// queries with an empty result while its project is still
    /// loading would answer the enrichment, and the first clicks,
    /// with silence; here every `(server, root)` pair the files map
    /// to is started, its probe document synced, and the adapters'
    /// readiness awaited in parallel — one slow server holds up none
    /// of the others. A server that fails to start is logged and
    /// skipped: warmup improves the queries, it does not gate them.
    pub async fn prewarm(&mut self, files: &[&Path], observer: Option<&dyn SplitObserver>) {
        let started = std::time::Instant::now();
        // One probe file per started server, in first-seen order: the
        // pair's first file is enough to ask about.
        let mut probes: Vec<(ServerId, String, PathBuf)> = Vec::new();
        for file in files {
            let Ok(resolved) = self.resolve_path(file) else {
                continue;
            };
            for name in self.server_names_for_file(file) {
                let Some(config) = self.config.get(name.as_str()) else {
                    continue;
                };
                let root = find_root(&resolved, &self.project, &config.root_markers);
                let key = (name.clone(), root);
                if !self.servers.contains_key(&key)
                    && self.server_for(&name, &resolved, observer).await.is_err()
                {
                    tracing::warn!("cannot start LSP server '{name}' for warmup — skipped");
                    continue;
                }
                let Some(server_id) = self.servers.get(&key) else {
                    continue;
                };
                if !probes.iter().any(|(seen, _, _)| seen == server_id) {
                    probes.push((server_id.clone(), name, resolved.clone()));
                }
            }
        }

        tracing::info!(
            "warmup: {} server(s) to bring ready for {} file(s)",
            probes.len(),
            files.len()
        );
        // The probe document open on each server: the readiness probe
        // asks about a symbol the file defines, so the file has to be
        // there to ask about.
        for (server_id, name, probe) in &probes {
            let language_id = self.language_id(name, probe);
            if let Err(err) = self.sync_document(server_id, probe, &language_id).await {
                tracing::warn!(
                    "cannot open the warmup document {} for '{name}': {err}",
                    probe.display()
                );
            }
        }

        // Wait for every server in parallel: the probes are I/O waits
        // on independent processes, and a review should not pay their
        // sum. A server nobody claims has no readiness beyond the
        // handshake starting it already awaited — nothing to wait for.
        let mut waiting = tokio::task::JoinSet::new();
        for (server_id, name, probe) in probes {
            let Some(adapter) = adapter_for(name.as_str()) else {
                continue;
            };
            // The probe outlives this loop's borrow of the client: the
            // process it waits on is kept alive by the clone.
            let Some(process) = self.processes.get(&server_id).map(Arc::clone) else {
                continue;
            };
            // The wait begins: the handshake answered, but the
            // server's project may still be loading — the observer
            // carries the wait while the probe runs.
            observer::report(
                observer,
                &SplitEvent::LSPWaiting {
                    server: name.clone(),
                },
            );
            let warmup = self.warmup;
            waiting.spawn(async move {
                adapter.wait_ready(&process, &probe, &warmup).await;
            });
        }
        while let Some(outcome) = waiting.join_next().await {
            if let Err(err) = outcome {
                tracing::warn!("a warmup probe did not finish: {err}");
            }
        }
        tracing::info!(
            "warmup: all servers ready in {:.1}s",
            started.elapsed().as_secs_f64()
        );
    }

    /// Collect every symbol `file` defines.
    ///
    /// The file is answered by every configured server whose
    /// `file_extensions` match it; each is served by the server process of its
    /// `(server, root)` pair, started on demand or reused from a previous
    /// call, and results are merged in sorted server-name order.
    ///
    /// Servers that fail to start, open, or answer contribute nothing and a
    /// `tracing` warning instead of failing the whole call.
    ///
    /// An `observer`, if given, receives [`SplitEvent::LSPServerStarted`]
    /// for every server process that has to start along the way.
    pub async fn definitions_in_file(
        &mut self,
        file: &Path,
        observer: Option<&dyn SplitObserver>,
    ) -> RediffResult<Vec<Definition>> {
        let mut definitions = Vec::new();
        for name in self.server_names_for_file(file) {
            match self.definitions_from_server(&name, file, observer).await {
                Ok(mut found) => definitions.append(&mut found),
                Err(err) => tracing::warn!(
                    "cannot collect definitions from {} via {name}: {err}",
                    file.display()
                ),
            }
        }
        Ok(definitions)
    }

    /// List the symbols defined in `text`, as if it were `file`'s
    /// contents. Used for the old side of a diff, which the checkout
    /// no longer holds.
    /// An `observer`, if given, receives [`SplitEvent::LSPServerStarted`]
    /// for every server process that has to start along the way.
    pub async fn definitions_in_content(
        &mut self,
        file: &Path,
        text: &str,
        observer: Option<&dyn SplitObserver>,
    ) -> RediffResult<Vec<Definition>> {
        let mut definitions = Vec::new();
        for name in self.server_names_for_file(file) {
            match self
                .definitions_from_text(&name, file, text, observer)
                .await
            {
                Ok(mut found) => definitions.append(&mut found),
                Err(err) => tracing::warn!(
                    "cannot collect definitions from {} via {name}: {err}",
                    file.display()
                ),
            }
        }
        // A renamed or deleted file's old path is not a path the checkout
        // holds, so nothing will ever re-sync the document just opened with
        // the old text — and while it stays open there it shadows the real
        // module tree: rust-analyzer resolves `mod foo;` to the open `foo.rs`
        // document before the on-disk `foo/mod.rs`, orphaning every symbol
        // inside it. Close it so a revision the tree has moved past cannot
        // poison the server. A modified or copied file's old path is a real
        // file the new side re-syncs from disk, so it is left to heal itself.
        if self.resolve_path(file).is_ok_and(|path| !path.exists()) {
            self.close_document_everywhere(file);
        }
        Ok(definitions)
    }

    /// Resolve the definition(s) of the symbol at `position` in `file`.
    ///
    /// Uses `textDocument/definition` on every server configured for the
    /// file's extension and merges the results. Positions are zero-based, per
    /// the LSP specification.
    ///
    /// An `observer`, if given, receives [`SplitEvent::LSPServerStarted`]
    /// for every server process that has to start along the way.
    pub async fn go_to_definition(
        &mut self,
        file: &Path,
        position: Position,
        observer: Option<&dyn SplitObserver>,
    ) -> RediffResult<Vec<Definition>> {
        let mut definitions = Vec::new();
        for name in self.server_names_for_file(file) {
            match self.definition_at(&name, file, position, observer).await {
                Ok(mut found) => definitions.append(&mut found),
                Err(err) => tracing::warn!(
                    "cannot resolve definition at {}:{}:{} via {name}: {err}",
                    file.display(),
                    position.line,
                    position.character
                ),
            }
        }
        Ok(definitions)
    }

    /// Find the reference(s) to the symbol at `position` in `file`.
    ///
    /// Uses `textDocument/references` on every server configured for the
    /// file's extension and merges the results; the declaration itself is not
    /// counted as a reference. Positions are zero-based, per the LSP
    /// specification.
    ///
    /// An `observer`, if given, receives [`SplitEvent::LSPServerStarted`]
    /// for every server process that has to start along the way.
    pub async fn find_references(
        &mut self,
        file: &Path,
        position: Position,
        observer: Option<&dyn SplitObserver>,
    ) -> RediffResult<Vec<Definition>> {
        let mut definitions = Vec::new();
        for name in self.server_names_for_file(file) {
            match self.references_at(&name, file, position, observer).await {
                Ok(mut found) => definitions.append(&mut found),
                Err(err) => tracing::warn!(
                    "cannot find references at {}:{}:{} via {name}: {err}",
                    file.display(),
                    position.line,
                    position.character
                ),
            }
        }
        Ok(definitions)
    }

    /// The hover docs for the symbol at `position` in `file`.
    ///
    /// Uses `textDocument/hover` on every server configured for the file's
    /// extension that advertises hover, merging what they answer — a
    /// server without the capability, or one saying nothing about the
    /// spot, contributes nothing. Positions are zero-based, per the LSP
    /// specification.
    ///
    /// An `observer`, if given, receives [`SplitEvent::LSPServerStarted`]
    /// for every server process that has to start along the way.
    pub async fn hover(
        &mut self,
        file: &Path,
        position: Position,
        observer: Option<&dyn SplitObserver>,
    ) -> RediffResult<Option<HoverDocs>> {
        let mut docs = Vec::new();
        for name in self.server_names_for_file(file) {
            match self.hover_at(&name, file, position, observer).await {
                Ok(Some(found)) => docs.push(found),
                Ok(None) => {}
                Err(err) => tracing::warn!(
                    "cannot read hover docs at {}:{}:{} via {name}: {err}",
                    file.display(),
                    position.line,
                    position.character
                ),
            }
        }
        Ok(HoverDocs::merged(docs))
    }

    /// Stop every running server gracefully.
    ///
    /// The client itself keeps working: later calls simply start the servers
    /// again, and every document is re-sent to the fresh processes.
    pub async fn shutdown(&mut self) {
        for (server_id, process) in std::mem::take(&mut self.processes) {
            // The handshake stops the server gracefully; dropping the
            // process afterwards kills and reaps the child — insurance
            // for a server that ignored it. Failures must not keep the
            // remaining servers alive.
            if let Err(err) = process.shutdown().await {
                tracing::warn!("cannot stop LSP server '{server_id}': {err}");
            }
        }
        self.servers.clear();
        self.abort_responders();
        // Fresh servers start empty: make sure every document is re-sent,
        // and the capabilities of the dead processes go with them.
        self.doc_states.clear();
        self.capabilities.clear();
    }

    /// Abort the responder tasks: they hold their servers alive, so they
    /// must not outlive the client — parked on a notification channel that
    /// only closes with their server, each would keep its `LspProcess`, and
    /// the server behind it, alive forever. Aborting reclaims them; a task
    /// that already ended ignores this.
    fn abort_responders(&mut self) {
        for responder in std::mem::take(&mut self.responders) {
            responder.abort();
        }
    }

    /// Configured server names handling `file`, sorted for determinism.
    fn server_names_for_file(&self, file: &Path) -> Vec<String> {
        let Some(extension) = file.extension().and_then(OsStr::to_str) else {
            tracing::debug!("no server can claim {}: no extension", file.display());
            return Vec::new();
        };

        let mut names: Vec<String> = self
            .config
            .iter()
            .filter(|(_, config)| {
                config
                    .file_extensions
                    .iter()
                    // Configs may list extensions with or without the dot.
                    .any(|ext| ext.trim_start_matches('.') == extension)
            })
            .map(|(name, _)| name.clone())
            .collect();
        names.sort();
        if names.is_empty() {
            tracing::debug!(
                "no configured server claims .{extension} — {} gets no answers",
                file.display()
            );
        }
        names
    }

    /// Language id to report for `file` on server `name`.
    fn language_id(&self, name: &str, file: &Path) -> String {
        let extension = file.extension().and_then(OsStr::to_str).unwrap_or("");
        self.config
            .get(name)
            .and_then(|config| config.language_ids.get(extension))
            .cloned()
            .unwrap_or_else(|| extension.to_string())
    }

    /// The started server for `name` working on `file`, reusing a cached one
    /// when the root matches, and spawning a new one otherwise. A freshly
    /// started server is reported to `observer` as
    /// [`SplitEvent::LSPServerStarted`]; cached ones are not.
    async fn server_for(
        &mut self,
        name: &str,
        file: &Path,
        observer: Option<&dyn SplitObserver>,
    ) -> RediffResult<ServerId> {
        let Some(config) = self.config.get(name) else {
            return Err(RediffError::LSPError(format!(
                "no configuration for LSP server '{name}'"
            )));
        };

        let root = find_root(file, &self.project, &config.root_markers);
        let key = (name.to_string(), root.clone());
        if let Some(server_id) = self.servers.get(&key) {
            return Ok(server_id.clone());
        }

        // The adapter the server's config key claims, if any: it knows
        // the environment the process needs and any private
        // notifications it expects answers to.
        let adapter = adapter_for(name);

        let server_id = format!("{name}-{}", self.next_server_id);
        self.next_server_id += 1;
        let mut process_config = build_process_config(&server_id, config, &root, &self.timeouts)?;

        // Only a server an adapter claims speaks a private protocol the
        // generic plumbing cannot answer itself: its notifications ride a
        // channel rediff owns, and the responder below feeds them to the
        // adapter — Volar-based servers (vue-language-server and friends)
        // proxy tsserver commands as `tsserver/request` notifications and
        // block every query until a `tsserver/response` comes back. A
        // server nobody claims forwards nothing.
        let (notification_tx, notification_rx) = if let Some(adapter) = adapter {
            // The review tree is a temporary worktree that never carries
            // the checkout's virtualenvs: the adapter is told where the
            // server roots, so it can point the process at the
            // checkout's environment — a monorepo keeps a `.venv` per
            // app, a plain project one at the root.
            let context = ServerContext {
                checkout: self.checkout.as_deref(),
                anchor: root
                    .strip_prefix(&self.project)
                    .unwrap_or_else(|_| Path::new("")),
            };
            for (env_key, env_value) in adapter.environment(&context) {
                process_config.environment.push((env_key, env_value));
            }
            let (tx, rx) = mpsc::unbounded_channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        // Spawns the process and runs the `initialize` handshake; a
        // failure drops the process along with it — its `Drop` kills and
        // reaps the child.
        let process = LspProcess::spawn(process_config, notification_tx)?;
        let capabilities = process
            .initialize(&root, std::slice::from_ref(&root))
            .await?;
        let process = Arc::new(process);

        // Feed the adapter every notification its server sends: the
        // adapter answers what the server blocks on. A failing notify
        // simply means the server is gone and nothing arrives anymore.
        if let (Some(adapter), Some(mut notification_rx)) = (adapter, notification_rx) {
            let process = Arc::clone(&process);
            let responder = tokio::spawn(async move {
                while let Some(notification) = notification_rx.recv().await {
                    adapter.notify(&notification, &process).await;
                }
            });
            self.responders.push(responder);
        }

        // Remember what the server advertised so unsupported queries
        // are skipped instead of sent. An unreadable capability set
        // stays permissive.
        match serde_json::from_value::<ServerCapabilities>(capabilities) {
            Ok(capabilities) => {
                self.capabilities.insert(server_id.clone(), capabilities);
            }
            Err(err) => {
                tracing::debug!(
                    "cannot read the capabilities of {name}: {err} — querying permissively"
                );
            }
        }

        observer::report(
            observer,
            &SplitEvent::LSPServerStarted {
                server: name.to_string(),
                root,
            },
        );
        self.processes
            .insert(server_id.clone(), Arc::clone(&process));
        self.servers.insert(key, server_id.clone());
        Ok(server_id)
    }

    /// The running process `server_id` names.
    fn process(&self, server_id: &str) -> RediffResult<&LspProcess> {
        self.processes
            .get(server_id)
            .map(Arc::as_ref)
            .ok_or_else(|| missing_server(server_id))
    }

    /// Whether `server_id` may be asked `check`: a query the server
    /// does not advertise is skipped; unknown capabilities stay
    /// permissive.
    fn may_ask(&self, server_id: &ServerId, check: impl Fn(&ServerCapabilities) -> bool) -> bool {
        self.capabilities.get(server_id).is_none_or(check)
    }

    /// Resolve `file` against the project root when it is relative.
    ///
    /// LSP documents need absolute URIs, and rediff's file paths are given
    /// relative to the repository being reviewed — not to the process's
    /// current directory, which is unrelated to the LSP root. Only a
    /// relative *project root* falls back to the current dir, since the root
    /// itself has to be anchored somewhere.
    fn resolve_path(&self, file: &Path) -> RediffResult<PathBuf> {
        // `join` keeps an already-absolute `file` untouched.
        let path = self.project.join(file);
        if path.is_absolute() {
            return Ok(path);
        }
        Ok(std::env::current_dir()?.join(path))
    }

    /// List the symbols `file` defines, reading its text from disk
    /// (the checked-out, new-side version).
    async fn definitions_from_server(
        &mut self,
        name: &str,
        file: &Path,
        observer: Option<&dyn SplitObserver>,
    ) -> RediffResult<Vec<Definition>> {
        let resolved = self.resolve_path(file)?;
        let text = String::from_utf8_lossy(&tokio::fs::read(&resolved).await?).into_owned();
        self.definitions_from_text(name, &resolved, &text, observer)
            .await
    }

    /// List the symbols defined in `text`, presented to the servers as
    /// `file`. This is how the old side of a diff is queried: its
    /// contents come from the old ref, not the working tree. The document
    /// is left holding this text; [`Self::definitions_in_content`] closes
    /// it again when `file` is a path the checkout no longer holds, so a
    /// stale old-side document never shadows the real module tree.
    async fn definitions_from_text(
        &mut self,
        name: &str,
        file: &Path,
        text: &str,
        observer: Option<&dyn SplitObserver>,
    ) -> RediffResult<Vec<Definition>> {
        let file = self.resolve_path(file)?;
        let server_id = self.server_for(name, &file, observer).await?;
        if !self.may_ask(&server_id, |caps| caps.document_symbol_provider.is_some()) {
            return Ok(Vec::new());
        }
        let language_id = self.language_id(name, &file);
        self.sync_text(&server_id, &file, &language_id, text)?;
        let uri = file_uri(&file)?;

        let answer = self
            .settling(|| async {
                self.process(&server_id)?
                    .document_symbol(uri.as_str())
                    .await
            })
            .await?;

        let mut definitions = Vec::new();
        flatten_document_symbols(name, &uri, &document_symbols(answer), &mut definitions);
        Ok(definitions)
    }

    /// Sync `file` onto server `server_id`, then resolve the definition(s) at
    /// `position`.
    async fn definition_at(
        &mut self,
        name: &str,
        file: &Path,
        position: Position,
        observer: Option<&dyn SplitObserver>,
    ) -> RediffResult<Vec<Definition>> {
        let file = self.resolve_path(file)?;
        let server_id = self.server_for(name, &file, observer).await?;
        if !self.may_ask(&server_id, |caps| caps.definition_provider.is_some()) {
            tracing::debug!(
                "definition at {}:{}:{} — '{name}' ({server_id}) does not advertise definitions; skipping",
                file.display(),
                position.line,
                position.character
            );
            return Ok(Vec::new());
        }
        let language_id = self.language_id(name, &file);
        self.sync_document(&server_id, &file, &language_id).await?;
        let uri = file_uri(&file)?;

        let answer = self
            .settling(|| async {
                self.process(&server_id)?
                    .definition(uri.as_str(), position.line, position.character)
                    .await
            })
            .await?;

        // The server found nothing at this position.
        if answer.is_null() {
            tracing::debug!(
                "'{name}' ({server_id}) answered nothing at {}:{}:{}",
                file.display(),
                position.line,
                position.character
            );
            return Ok(Vec::new());
        }
        let response: GotoDefinitionResponse = serde_json::from_value(answer).map_err(|err| {
            RediffError::LSPError(format!("'{name}' answered an unreadable definition: {err}"))
        })?;
        let found = match response {
            GotoDefinitionResponse::Scalar(location) => {
                vec![Definition::from_location(name, &location)]
            }
            GotoDefinitionResponse::Array(locations) => locations
                .iter()
                .map(|location| Definition::from_location(name, location))
                .collect(),
            GotoDefinitionResponse::Link(links) => links
                .iter()
                .map(|link| Definition::from_location_link(name, link))
                .collect(),
        };
        tracing::debug!(
            "'{name}' ({server_id}) answered {} definition(s) at {}:{}:{}",
            found.len(),
            file.display(),
            position.line,
            position.character
        );
        Ok(found)
    }

    /// Sync `file` onto server `name`'s process, then list the references to
    /// the symbol at `position` there.
    async fn references_at(
        &mut self,
        name: &str,
        file: &Path,
        position: Position,
        observer: Option<&dyn SplitObserver>,
    ) -> RediffResult<Vec<Definition>> {
        let file = self.resolve_path(file)?;
        let server_id = self.server_for(name, &file, observer).await?;
        if !self.may_ask(&server_id, |caps| caps.references_provider.is_some()) {
            tracing::debug!(
                "references at {}:{}:{} — '{name}' ({server_id}) does not advertise references; skipping",
                file.display(),
                position.line,
                position.character
            );
            return Ok(Vec::new());
        }
        let language_id = self.language_id(name, &file);
        self.sync_document(&server_id, &file, &language_id).await?;
        let uri = file_uri(&file)?;

        // `include_declaration` stays off: the declaration itself is not a
        // reference.
        let answer = self
            .settling(|| async {
                self.process(&server_id)?
                    .references(uri.as_str(), position.line, position.character, false)
                    .await
            })
            .await?;
        let locations: Vec<Location> = serde_json::from_value(answer).map_err(|err| {
            RediffError::LSPError(format!("'{name}' answered unreadable references: {err}"))
        })?;

        let found: Vec<Definition> = locations
            .iter()
            .map(|location| Definition::from_location(name, location))
            .collect();
        tracing::debug!(
            "'{name}' ({server_id}) answered {} reference(s) at {}:{}:{}",
            found.len(),
            file.display(),
            position.line,
            position.character
        );
        Ok(found)
    }

    /// Sync `file` onto server `name`'s process, then read the hover docs
    /// at `position` there. A server without the hover capability, or one
    /// saying nothing about the spot, answers `None`.
    async fn hover_at(
        &mut self,
        name: &str,
        file: &Path,
        position: Position,
        observer: Option<&dyn SplitObserver>,
    ) -> RediffResult<Option<HoverDocs>> {
        let file = self.resolve_path(file)?;
        let server_id = self.server_for(name, &file, observer).await?;
        if !self.may_ask(&server_id, |caps| caps.hover_provider.is_some()) {
            tracing::debug!(
                "hover at {}:{}:{} — '{name}' ({server_id}) does not advertise hover; skipping",
                file.display(),
                position.line,
                position.character
            );
            return Ok(None);
        }
        let language_id = self.language_id(name, &file);
        self.sync_document(&server_id, &file, &language_id).await?;
        let uri = file_uri(&file)?;

        let answer = self
            .settling(|| async {
                self.process(&server_id)?
                    .hover(uri.as_str(), position.line, position.character)
                    .await
            })
            .await?;

        let hover = if answer.is_null() {
            None
        } else {
            Some(serde_json::from_value::<Hover>(answer).map_err(|err| {
                RediffError::LSPError(format!("'{name}' answered an unreadable hover: {err}"))
            })?)
        };
        let docs = hover.map(|hover| HoverDocs::from_contents(&hover.contents));
        tracing::debug!(
            "'{name}' ({server_id}) {} at {}:{}:{} (hover)",
            if docs.is_some() {
                "answered"
            } else {
                "answered nothing"
            },
            file.display(),
            position.line,
            position.character
        );
        Ok(docs)
    }

    /// Repo-relative path for a `file://` URI returned by a server
    /// (e.g. a `find_references` hit), or `None` when the URI is not a
    /// file under the project.
    pub fn relative_path(&self, uri: &Uri) -> Option<PathBuf> {
        let decoded = urlencoding::decode(uri.path().as_str()).ok()?;
        let absolute = PathBuf::from(decoded.as_ref());
        let root = if self.project.is_absolute() {
            self.project.clone()
        } else {
            std::env::current_dir().ok()?.join(&self.project)
        };
        absolute.strip_prefix(&root).ok().map(Path::to_path_buf)
    }

    /// Push `path`'s on-disk text to server `server_id` unless it is
    /// unchanged since the last sync; opens the document the first
    /// time, updates it after.
    async fn sync_document(
        &mut self,
        server_id: &str,
        path: &Path,
        language_id: &str,
    ) -> RediffResult<()> {
        let text = String::from_utf8_lossy(&tokio::fs::read(path).await?).into_owned();
        self.sync_text(server_id, path, language_id, &text)
    }

    /// Push `text` for `path` to server `server_id` unless it is
    /// unchanged since the last sync.
    fn sync_text(
        &mut self,
        server_id: &str,
        path: &Path,
        language_id: &str,
        text: &str,
    ) -> RediffResult<()> {
        let uri = file_uri(path)?;
        let digest = Sha256::digest(text.as_bytes()).to_vec();
        let uri_str = uri.as_str().to_string();

        let state_key = (server_id.to_string(), uri);
        if self
            .doc_states
            .get(&state_key)
            .is_some_and(|known| *known == digest)
        {
            tracing::trace!(
                "{} unchanged on {server_id} — not re-syncing",
                path.display()
            );
            return Ok(());
        }
        let synced_before = self.doc_states.insert(state_key, digest).is_some();

        if synced_before {
            tracing::debug!("pushed changed {} to {server_id}", path.display());
            self.process(server_id)?.did_change(&uri_str, text)?;
        } else {
            tracing::debug!("opened {} on {server_id}", path.display());
            self.process(server_id)?
                .did_open(&uri_str, language_id, text)?;
        }
        Ok(())
    }

    /// Close `file`'s document on every server that currently holds it and
    /// forget the sync state. Best effort: a failure here only lets a stale
    /// document linger, exactly as it would have before.
    fn close_document_everywhere(&mut self, file: &Path) {
        let Ok(resolved) = self.resolve_path(file) else {
            return;
        };
        let Ok(uri) = file_uri(&resolved) else {
            return;
        };
        let held_on: Vec<(String, Uri)> = self
            .doc_states
            .keys()
            .filter(|key| key.1.as_str() == uri.as_str())
            .cloned()
            .collect();
        for (server_id, held) in held_on {
            let closed = self
                .process(&server_id)
                .and_then(|process| process.did_close(held.as_str()));
            match closed {
                Ok(()) => {
                    tracing::debug!(
                        "closed {} on {server_id} — old-side text must not linger",
                        resolved.display()
                    );
                }
                Err(err) => {
                    tracing::warn!("cannot close {} on {server_id}: {err}", resolved.display());
                }
            }
            self.doc_states.remove(&(server_id, held));
        }
    }

    /// Run `operation`, retrying while the server answers `ContentModified` —
    /// that error means a document we just synced is still settling.
    async fn settling<T, F, Fut>(&self, mut operation: F) -> RediffResult<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = RediffResult<T>>,
    {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match operation().await {
                // The server's `ContentModified` (-32801) answer, which
                // [`LspProcess`] relays as this variant: pause and try
                // again once the document has settled.
                Err(RediffError::LSPContentModified(_)) if attempt < QUERY_ATTEMPTS => {
                    tokio::time::sleep(RETRY_DELAY).await;
                }
                result => return result,
            }
        }
    }
}

impl Drop for LSPClient {
    fn drop(&mut self) {
        // A client dropped without `shutdown` — a torn-down review, an
        // error path — would otherwise leak every server its responders
        // hold: the processes map lets go, but the clones the responder
        // tasks carry keep each `LspProcess` alive. Aborting is
        // fire-and-forget and needs no runtime context, so it is safe from
        // a drop running anywhere — the same call `shutdown` makes.
        self.abort_responders();
    }
}

/// The adapter claiming server `name` — its `[lsp.<name>]` config key —
/// when one of the server implementations knows it. Servers nobody
/// claims get the generic treatment: the inherited environment and no
/// notification forwarding. More keys join as servers need handling.
fn adapter_for(name: &str) -> Option<&'static (dyn ServerAdapter + Sync)> {
    match name {
        "pyrefly" => Some(&Pyrefly),
        "rust-analyzer" => Some(&RustAnalyzer),
        "vue-language-server" => Some(&Vue),
        _ => None,
    }
}

/// Build the [`LspProcess`] configuration for server `server_id` working on
/// `root`.
///
/// The root is also advertised as the workspace folder (inside
/// `initialize`): some servers only prepare their per-workspace settings
/// for folders listed there, and without one they treat every document as
/// excluded. The timeouts come from the client's [`LspTimeouts`].
fn build_process_config(
    server_id: &str,
    config: &LSPConfig,
    root: &Path,
    timeouts: &LspTimeouts,
) -> RediffResult<LspProcessConfig> {
    let Some(program) = config.cmd.first() else {
        return Err(RediffError::IncorrectLSPCommand(format!(
            "{server_id} LSP server command is incorrect"
        )));
    };

    Ok(LspProcessConfig {
        server_id: server_id.to_string(),
        command: program.clone(),
        args: config.cmd.iter().skip(1).cloned().collect(),
        // The process runs in the root: servers resolve relative paths
        // and their own discovery from there.
        working_directory: Some(root.to_path_buf()),
        environment: Vec::new(),
        timeouts: timeouts.clone(),
    })
}

/// The symbols a `documentSymbol` answer carries, in the nested
/// `DocumentSymbol` shape [`flatten_document_symbols`] reads. A server
/// answers either `DocumentSymbol[]` or — when the client advertised no
/// hierarchical document symbols, which rediff does not — the flat
/// `SymbolInformation[]`; the flat ones convert by taking their
/// location's range as both their ranges. An answer that is neither
/// carries no symbols.
#[allow(deprecated)] // The spec-deprecated `deprecated` fields are still the structs' fields.
fn document_symbols(answer: serde_json::Value) -> Vec<DocumentSymbol> {
    if answer.is_null() {
        return Vec::new();
    }
    if let Ok(symbols) = serde_json::from_value::<Vec<DocumentSymbol>>(answer.clone()) {
        return symbols;
    }
    let Ok(infos) = serde_json::from_value::<Vec<SymbolInformation>>(answer) else {
        return Vec::new();
    };
    infos
        .into_iter()
        .map(|info| {
            // A deprecated flag becomes the DEPRECATED tag:
            // `DocumentSymbol`'s own field is deprecated by the
            // spec, the tag is its replacement.
            let mut tags = info.tags.unwrap_or_default();
            if info.deprecated.unwrap_or(false) {
                tags.push(SymbolTag::DEPRECATED);
            }
            DocumentSymbol {
                name: info.name,
                detail: None,
                kind: info.kind,
                tags: Some(tags),
                deprecated: None,
                range: info.location.range,
                selection_range: info.location.range,
                children: None,
            }
        })
        .collect()
}

/// The error for a query aimed at a server that is no longer running.
fn missing_server(server_id: &str) -> RediffError {
    RediffError::LSPError(format!("'{server_id}' is not running"))
}

/// Walk up from `file` until a directory contains any of `markers`; fall back
/// to the project directory when nothing matches.
fn find_root(file: &Path, project: &Path, markers: &[String]) -> PathBuf {
    if let Some(directory) = file.parent() {
        for ancestor in directory.ancestors() {
            if markers.iter().any(|marker| ancestor.join(marker).exists()) {
                return ancestor.to_path_buf();
            }
        }
    }
    project.to_path_buf()
}

pub fn file_uri(path: &Path) -> RediffResult<Uri> {
    if !path.is_absolute() {
        return Err(RediffError::LSPError(format!(
            "file URIs need an absolute path, got {}: resolve it against the project root first",
            path.display()
        )));
    }

    // Encode every path segment so arbitrary file names survive URI parsing;
    // the separating slashes stay as they are.
    let encoded = path
        .to_string_lossy()
        .split('/')
        .map(urlencoding::encode)
        .collect::<Vec<_>>()
        .join("/");
    Uri::from_str(&format!("file://{encoded}")).map_err(|err| {
        RediffError::LSPError(format!(
            "cannot build file URI for {}: {err}",
            path.display()
        ))
    })
}

/// Flatten hierarchical `documentSymbol` results into a flat definition list.
fn flatten_document_symbols(
    server: &str,
    uri: &Uri,
    symbols: &[DocumentSymbol],
    definitions: &mut Vec<Definition>,
) {
    for symbol in symbols {
        definitions.push(Definition {
            server: server.to_string(),
            uri: uri.clone(),
            range: symbol.range,
            name: Some(symbol.name.clone()),
            kind: Some(symbol.kind),
        });
        if let Some(children) = &symbol.children {
            flatten_document_symbols(server, uri, children, definitions);
        }
    }
}

#[cfg(test)]
mod tests {
    use lsp_types::{Range, SymbolKind};

    use super::*;

    #[test]
    fn find_root_stops_at_a_marker() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        // `.git` may be a file (worktrees), so `exists()` covers both shapes.
        std::fs::write(dir.path().join("a/b/.git"), b"").unwrap();
        let file = dir.path().join("a/b/c.rs");

        let root = find_root(&file, Path::new("/nonexistent"), &[".git".to_string()]);
        assert_eq!(root, dir.path().join("a/b"));

        // Without a match, the project directory is the fallback.
        let root = find_root(&file, Path::new("/fallback"), &["package.json".to_string()]);
        assert_eq!(root, PathBuf::from("/fallback"));
    }

    #[test]
    fn file_uri_round_trips() {
        let uri = file_uri(Path::new("/home/user/my file.rs")).unwrap();
        assert_eq!(uri.as_str(), "file:///home/user/my%20file.rs");
    }

    #[test]
    fn file_uri_rejects_relative_paths() {
        // Callers resolve against the project root first; a relative path
        // here would mean the wrong anchor was used.
        assert!(file_uri(Path::new("src/main.rs")).is_err());
    }

    #[test]
    fn resolve_path_anchors_relative_files_at_the_project_root() {
        let client = LSPClient::new(HashMap::new(), LspTimeouts::default(), Path::new("/proj"));

        // Relative files land under the project root, not under the CWD.
        assert_eq!(
            client.resolve_path(Path::new("src/main.rs")).unwrap(),
            PathBuf::from("/proj/src/main.rs")
        );
        // Absolute files pass through untouched.
        assert_eq!(
            client
                .resolve_path(Path::new("/elsewhere/main.rs"))
                .unwrap(),
            PathBuf::from("/elsewhere/main.rs")
        );

        // A relative project root is itself anchored at the current dir.
        let client = LSPClient::new(HashMap::new(), LspTimeouts::default(), Path::new("."));
        let resolved = client.resolve_path(Path::new("src/main.rs")).unwrap();
        assert!(resolved.is_absolute());
        assert_eq!(
            resolved,
            std::env::current_dir().unwrap().join("./src/main.rs")
        );
    }

    #[test]
    #[allow(deprecated)] // `DocumentSymbol::deprecated` is deprecated by the spec but still in the struct.
    fn flatten_document_symbols_includes_children() {
        let uri = file_uri(Path::new("/tmp/example.rs")).unwrap();
        let child = DocumentSymbol {
            name: "inner".to_string(),
            detail: None,
            kind: SymbolKind::METHOD,
            tags: None,
            deprecated: None,
            range: Range {
                start: Position {
                    line: 1,
                    character: 4,
                },
                end: Position {
                    line: 1,
                    character: 9,
                },
            },
            selection_range: Range {
                start: Position {
                    line: 1,
                    character: 4,
                },
                end: Position {
                    line: 1,
                    character: 9,
                },
            },
            children: None,
        };
        let parent = DocumentSymbol {
            name: "outer".to_string(),
            detail: None,
            kind: SymbolKind::STRUCT,
            tags: None,
            deprecated: None,
            range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: 2,
                    character: 1,
                },
            },
            selection_range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: 2,
                    character: 5,
                },
            },
            children: Some(vec![child]),
        };

        let mut definitions = Vec::new();
        flatten_document_symbols("rust-analyzer", &uri, &[parent], &mut definitions);

        assert_eq!(definitions.len(), 2);
        assert_eq!(definitions[0].name.as_deref(), Some("outer"));
        assert_eq!(definitions[0].kind, Some(SymbolKind::STRUCT));
        assert_eq!(definitions[1].name.as_deref(), Some("inner"));
        assert_eq!(definitions[1].kind, Some(SymbolKind::METHOD));
    }

    #[test]
    fn relative_path_maps_file_uris_under_the_project() {
        let client = LSPClient::new(HashMap::new(), LspTimeouts::default(), Path::new("/proj"));
        let uri = file_uri(Path::new("/proj/src/my file.rs")).unwrap();
        assert_eq!(
            client.relative_path(&uri),
            Some(PathBuf::from("src/my file.rs"))
        );
        // Outside the project there is no repo-relative path.
        let uri = file_uri(Path::new("/elsewhere/main.rs")).unwrap();
        assert_eq!(client.relative_path(&uri), None);
    }

    #[test]
    fn server_names_match_extensions_with_or_without_dot() {
        let config: HashMap<String, LSPConfig> = [(
            "rust".to_string(),
            LSPConfig {
                cmd: vec!["rust-analyzer".to_string()],
                file_extensions: vec![".rs".to_string()],
                root_markers: vec!["Cargo.toml".to_string()],
                language_ids: [("rs".to_string(), "rust".to_string())].into(),
            },
        )]
        .into();
        let client = LSPClient::new(config, LspTimeouts::default(), Path::new("."));

        assert_eq!(
            client.server_names_for_file(Path::new("src/main.rs")),
            vec!["rust".to_string()]
        );
        assert_eq!(
            client.server_names_for_file(Path::new("Makefile")),
            Vec::<String>::new()
        );
        assert_eq!(client.language_id("rust", Path::new("src/main.rs")), "rust");
        assert_eq!(
            client.language_id("rust", Path::new("src/main.unknown")),
            "unknown"
        );
    }

    #[test]
    fn server_names_are_sorted_and_language_id_falls_back() {
        let mk = |cmd: &str, exts: &[&str]| LSPConfig {
            cmd: vec![cmd.to_string()],
            file_extensions: exts.iter().map(ToString::to_string).collect(),
            root_markers: vec![],
            language_ids: HashMap::new(),
        };
        let config: HashMap<String, LSPConfig> = [
            ("zeta".to_string(), mk("zeta-ls", &["txt"])),
            ("alpha".to_string(), mk("alpha-ls", &[".txt"])),
            ("other".to_string(), mk("other-ls", &["rs"])),
        ]
        .into();
        let client = LSPClient::new(config, LspTimeouts::default(), Path::new("."));
        // Both `.txt` spellings match; results come back name-sorted.
        assert_eq!(
            client.server_names_for_file(Path::new("a.txt")),
            vec!["alpha".to_string(), "zeta".to_string()]
        );
        // Unknown server name / extension-less file: fall back to the
        // extension, then to the empty string.
        assert_eq!(client.language_id("missing", Path::new("a.txt")), "txt");
        assert_eq!(client.language_id("alpha", Path::new("Makefile")), "");
    }

    #[test]
    fn find_root_without_parent_falls_back_to_project() {
        let root = find_root(
            Path::new("file.rs"),
            Path::new("/fallback"),
            &[".git".to_string()],
        );
        assert_eq!(root, PathBuf::from("/fallback"));
    }

    #[test]
    fn file_uri_encodes_reserved_characters_per_segment() {
        let uri = file_uri(Path::new("/home/user/a+b#c/d e.rs")).unwrap();
        assert_eq!(uri.as_str(), "file:///home/user/a%2Bb%23c/d%20e.rs");
    }

    #[tokio::test(start_paused = true)]
    async fn settling_retries_content_modified_then_succeeds() {
        let client = LSPClient::new(HashMap::new(), LspTimeouts::default(), Path::new("."));
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let value = client
            .settling(|| {
                let attempts = std::sync::Arc::clone(&attempts);
                async move {
                    let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    if attempt < 3 {
                        Err(RediffError::LSPContentModified("settling".into()))
                    } else {
                        Ok(42)
                    }
                }
            })
            .await
            .unwrap();
        assert_eq!(value, 42);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn settling_gives_up_after_query_attempts_and_never_retries_other_errors() {
        let client = LSPClient::new(HashMap::new(), LspTimeouts::default(), Path::new("."));
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let err = client
            .settling(|| {
                let attempts = std::sync::Arc::clone(&attempts);
                async move {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err::<(), _>(RediffError::LSPContentModified("settling".into()))
                }
            })
            .await
            .unwrap_err();
        assert!(matches!(err, RediffError::LSPContentModified(_)));
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            QUERY_ATTEMPTS
        );

        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let err = client
            .settling(|| {
                let attempts = std::sync::Arc::clone(&attempts);
                async move {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err::<(), _>(RediffError::LSPError("boom".into()))
                }
            })
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "LSP error: boom");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn process_config_runs_the_server_in_its_root() {
        let config = LSPConfig {
            cmd: vec!["rust-analyzer".to_string(), "--lsp".to_string()],
            file_extensions: vec!["rs".to_string()],
            root_markers: vec!["Cargo.toml".to_string()],
            language_ids: HashMap::new(),
        };

        let timeouts = LspTimeouts {
            startup_secs: 7.0,
            request_secs: 0.2,
        };
        let cfg = build_process_config("rust-analyzer-0", &config, Path::new("/repo"), &timeouts)
            .unwrap();
        assert_eq!(cfg.server_id, "rust-analyzer-0");
        assert_eq!(cfg.command, "rust-analyzer");
        // Everything past the command rides as arguments.
        assert_eq!(cfg.args, vec!["--lsp".to_string()]);
        // The process runs in the root; the root is advertised as the
        // workspace folder inside `initialize` (covered by
        // `process.rs`'s `initialize_params` test).
        assert_eq!(cfg.working_directory, Some(PathBuf::from("/repo")));
        assert_eq!(cfg.environment, Vec::new());
        // The configured timeouts ride through, fractions included.
        assert_eq!(cfg.timeouts.startup_timeout(), Duration::from_secs_f64(7.0));
        assert_eq!(cfg.timeouts.request_timeout(), Duration::from_millis(200));

        // The empty-command guard still fires.
        let empty = LSPConfig {
            cmd: vec![],
            ..config
        };
        assert!(matches!(
            build_process_config("rust-analyzer-0", &empty, Path::new("/repo"), &timeouts),
            Err(RediffError::IncorrectLSPCommand(_))
        ));
    }

    /// The dual-shape `documentSymbol` answer: the nested `DocumentSymbol`
    /// shape passes through, the flat `SymbolInformation` shape converts
    /// (its location's range becomes both ranges, its deprecated flag
    /// becomes the tag), and anything else carries no symbols.
    #[test]
    #[allow(deprecated)] // `DocumentSymbol::deprecated`/`SymbolInformation::deprecated` are spec-deprecated but still fields.
    fn document_symbols_reads_both_answer_shapes() {
        let uri = file_uri(Path::new("/tmp/example.rs")).unwrap();
        let range = serde_json::json!({
            "start": { "line": 1, "character": 4 },
            "end": { "line": 1, "character": 9 }
        });

        // Nested: `DocumentSymbol[]`.
        let nested = serde_json::json!([{
            "name": "outer",
            "kind": 23,
            "range": range,
            "selectionRange": range,
            "children": [{
                "name": "inner",
                "kind": 6,
                "range": range,
                "selectionRange": range
            }]
        }]);
        let symbols = document_symbols(nested);
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "outer");
        assert_eq!(symbols[0].children.as_ref().map(Vec::len), Some(1));

        // Flat: `SymbolInformation[]` — the deprecated flag rides the tag.
        let flat = serde_json::json!([{
            "name": "OLD",
            "kind": 14,
            "deprecated": true,
            "location": { "uri": uri.as_str(), "range": range }
        }]);
        let mut definitions = Vec::new();
        flatten_document_symbols(
            "rust-analyzer",
            &uri,
            &document_symbols(flat),
            &mut definitions,
        );
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].name.as_deref(), Some("OLD"));
        assert_eq!(definitions[0].kind, Some(SymbolKind::CONSTANT));

        // Neither shape — no symbols, and `null` is no symbols either.
        assert_eq!(
            document_symbols(serde_json::json!({"nope": true})),
            Vec::new()
        );
        assert_eq!(document_symbols(serde_json::Value::Null), Vec::new());
    }

    /// The registry claims the servers rediff treats specially by their
    /// config key; every other name gets no adapter and the generic
    /// treatment.
    #[test]
    fn adapter_for_claims_the_known_servers() {
        assert!(adapter_for("rust-analyzer").is_some());
        assert!(adapter_for("pyrefly").is_some());
        assert!(adapter_for("vue-language-server").is_some());
        assert!(adapter_for("gopls").is_none());
        assert!(adapter_for("").is_none());
    }

    /// Warmup starts nothing for files no configured server claims —
    /// an unconfigured review warms no servers and fails no query.
    #[tokio::test]
    async fn prewarm_starts_nothing_without_a_matching_server() {
        let mut client = LSPClient::new(HashMap::new(), LspTimeouts::default(), Path::new("."));
        client.prewarm(&[Path::new("a.txt")], None).await;
        assert!(client.servers.is_empty());
    }

    #[tokio::test]
    async fn server_for_rejects_missing_config_and_empty_command() {
        let mut client = LSPClient::new(HashMap::new(), LspTimeouts::default(), Path::new("."));
        let err = client
            .server_for("nope", Path::new("/proj/a.txt"), None)
            .await
            .unwrap_err();
        assert!(matches!(err, RediffError::LSPError(_)), "got {err}");

        let config: HashMap<String, LSPConfig> = [(
            "empty".to_string(),
            LSPConfig {
                cmd: vec![],
                file_extensions: vec!["txt".to_string()],
                root_markers: vec![],
                language_ids: HashMap::new(),
            },
        )]
        .into();
        let mut client = LSPClient::new(config, LspTimeouts::default(), Path::new("."));
        let err = client
            .server_for("empty", Path::new("/proj/a.txt"), None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, RediffError::IncorrectLSPCommand(_)),
            "got {err}"
        );
    }

    #[tokio::test]
    async fn queries_without_a_matching_server_are_empty_not_errors() {
        let mut client = LSPClient::new(HashMap::new(), LspTimeouts::default(), Path::new("."));
        assert!(
            client
                .definitions_in_file(Path::new("a.txt"), None)
                .await
                .unwrap()
                .is_empty(),
            "an unconfigured server must answer empty"
        );
        assert!(
            client
                .go_to_definition(
                    Path::new("a.txt"),
                    Position {
                        line: 0,
                        character: 0
                    },
                    None,
                )
                .await
                .unwrap()
                .is_empty(),
            "an unconfigured server must answer empty"
        );
        assert!(
            client
                .find_references(
                    Path::new("a.txt"),
                    Position {
                        line: 0,
                        character: 0
                    },
                    None,
                )
                .await
                .unwrap()
                .is_empty(),
            "an unconfigured server must answer empty"
        );
    }

    #[tokio::test]
    async fn a_server_that_fails_to_start_contributes_nothing() {
        let config: HashMap<String, LSPConfig> = [(
            "dead".to_string(),
            LSPConfig {
                cmd: vec!["rediff-no-such-lsp-binary".to_string()],
                file_extensions: vec!["txt".to_string()],
                root_markers: vec![],
                language_ids: HashMap::new(),
            },
        )]
        .into();
        let mut client = LSPClient::new(config, LspTimeouts::default(), Path::new("."));
        assert!(
            client
                .definitions_in_file(Path::new("a.txt"), None)
                .await
                .unwrap()
                .is_empty(),
            "a server that failed to start must answer empty"
        );
        // The same failure is swallowed, with a warning, by the other
        // two query entry points.
        assert!(
            client
                .go_to_definition(
                    Path::new("a.txt"),
                    Position {
                        line: 0,
                        character: 0
                    },
                    None,
                )
                .await
                .unwrap()
                .is_empty(),
            "a server that failed to start must answer empty"
        );
        assert!(
            client
                .find_references(
                    Path::new("a.txt"),
                    Position {
                        line: 0,
                        character: 0
                    },
                    None,
                )
                .await
                .unwrap()
                .is_empty(),
            "a server that failed to start must answer empty"
        );
    }

    #[tokio::test]
    async fn dropping_the_client_aborts_its_responder_tasks() {
        // A responder parks on its server's notification channel and holds
        // the server alive; only an abort ends it. A client dropped without
        // `shutdown` must still abort them, or every server its responders
        // hold leaks.
        let mut client = LSPClient::new(HashMap::new(), LspTimeouts::default(), Path::new("/proj"));
        let task = tokio::spawn(std::future::pending::<()>());
        let probe = task.abort_handle();
        client.responders.push(task);

        drop(client);

        // The abort is queued for the runtime; give it the wheel to run.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            probe.is_finished(),
            "dropping the client must abort its responder tasks"
        );
    }
}
