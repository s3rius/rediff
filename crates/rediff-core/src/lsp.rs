use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    future::Future,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use lsp_bridge::protocol::ServerCapabilities;
use lsp_bridge::{
    LspClient, LspServer, LspServerConfig,
    error::{LspBridgeError, LspError},
    server::ServerId,
};
use lsp_types::{
    DocumentSymbol, GotoDefinitionResponse, HoverContents, Location, LocationLink, MarkedString,
    MarkupKind, Position, Range, SymbolKind, Uri,
};
use sha2::{Digest, Sha256};

use crate::{
    RediffError,
    config::{LSPConfig, LspTimeouts},
    error::RediffResult,
    observer::{self, SplitEvent, SplitObserver},
};

/// Pause between attempts when a server answers `ContentModified` — the
/// document is still settling after a sync.
const RETRY_DELAY: Duration = Duration::from_millis(250);
/// How many attempts a query gets before giving up on `ContentModified`.
const QUERY_ATTEMPTS: usize = 3;

/// A definition collected from a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    /// Name of the LSP server that produced this definition.
    pub server: String,
    /// File the definition lives in.
    pub uri: Uri,
    /// Range of the definition inside [`Self::uri`].
    pub range: Range,
    /// Symbol name, when the server provided one (plain
    /// `textDocument/definition` locations carry no name).
    pub name: Option<String>,
    /// Symbol kind, when the server provided one.
    pub kind: Option<SymbolKind>,
}

impl Definition {
    /// 1-based, inclusive span of this definition's range. An end at
    /// column 0 belongs to the preceding line, not this one.
    pub const fn span(&self) -> (usize, usize) {
        let start = self.range.start.line as usize + 1;
        let mut end = self.range.end.line as usize + 1;
        if end > start && self.range.end.character == 0 {
            end -= 1;
        }
        (start, end)
    }

    fn from_location(server: &str, location: &Location) -> Self {
        Self {
            server: server.to_string(),
            uri: location.uri.clone(),
            range: location.range,
            name: None,
            kind: None,
        }
    }

    fn from_location_link(server: &str, link: &LocationLink) -> Self {
        Self {
            server: server.to_string(),
            uri: link.target_uri.clone(),
            range: link.target_selection_range,
            name: None,
            kind: None,
        }
    }
}

/// The docs a hover answer carries: the server's text about the symbol,
/// and whether it rides as markdown — fences and all — or plain prose.
///
/// What the review's hover card renders is the whole of it; the range
/// the hover covered stays behind, the card naming the symbol by the
/// word the reviewer hovers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverDocs {
    pub markdown: bool,
    pub text: String,
}

impl HoverDocs {
    /// One server's hover contents as docs: a markup answer keeps its
    /// markdown, a marked string rides plain unless it names markdown,
    /// and several parts join into one text.
    fn from_contents(contents: &HoverContents) -> Self {
        match contents {
            HoverContents::Markup(markup) => Self {
                markdown: markup.kind == MarkupKind::Markdown,
                text: markup.value.clone(),
            },
            HoverContents::Scalar(scalar) => Self::from_marked_string(scalar),
            HoverContents::Array(items) => {
                let parts: Vec<Self> = items.iter().map(Self::from_marked_string).collect();
                // The parts join as one answer: the markdown flag
                // stands when any part carries it, the way [`Self::merged`]
                // joins several servers' answers.
                Self::merged(parts).unwrap_or(Self {
                    markdown: false,
                    text: String::new(),
                })
            }
        }
    }

    /// One marked string as docs: plain text unless it names markdown —
    /// a language hint of `markdown` marks the answer as such, and any
    /// other hint (a code language) leaves it plain: the review colors
    /// no code of its own here.
    fn from_marked_string(scalar: &MarkedString) -> Self {
        match scalar {
            MarkedString::String(text) => Self {
                markdown: false,
                text: text.clone(),
            },
            MarkedString::LanguageString(language) => Self {
                markdown: language.language.eq_ignore_ascii_case("markdown"),
                text: language.value.clone(),
            },
        }
    }

    /// Several servers' docs as one: every text rides in order, and the
    /// markdown flag stands when any answer carries markdown.
    fn merged(docs: Vec<Self>) -> Option<Self> {
        let mut docs = docs.into_iter();
        let mut first = docs.next()?;
        let mut markdown = first.markdown;
        for doc in docs {
            markdown |= doc.markdown;
            first.text.push_str("\n\n");
            first.text.push_str(&doc.text);
        }
        first.markdown = markdown;
        Some(first)
    }
}

/// Collects definitions from files by talking to language servers through
/// [`lsp_bridge`].
///
/// One server process is kept per `(server name, root)` pair and shared by
/// every file that maps to it; see [`LSPClient::definitions_in_file`],
/// [`LSPClient::go_to_definition`] and [`LSPClient::find_references`].
pub struct LSPClient {
    project: PathBuf,
    config: HashMap<String, LSPConfig>,
    /// Timeouts every started server gets; see [`LspTimeouts`].
    timeouts: LspTimeouts,
    /// The lsp-bridge client owning every server process.
    bridge: LspClient,
    /// Started servers, keyed by (server name, root).
    servers: HashMap<(String, PathBuf), ServerId>,
    /// Capabilities reported by each started server, fetched once
    /// after startup. Queries the server does not advertise are
    /// skipped instead of sent into a 30-second hole.
    capabilities: HashMap<ServerId, ServerCapabilities>,
    /// Servers that timed out on a request: the bridge drops
    /// server→client requests such as `workspace/configuration`,
    /// so some servers wait forever for an answer that never comes.
    /// Once one times out, it is skipped for the rest of the
    /// session instead of stalling every file it would have served.
    unresponsive: HashSet<ServerId>,
    /// SHA-256 of the text last synced, per (server, document) — unchanged
    /// files are never pushed to a server twice.
    doc_states: HashMap<(ServerId, Uri), Vec<u8>>,
    /// The responder tasks of the started servers — server-specific
    /// round-trips the bridge cannot answer itself (the tsserver one for
    /// now). Each holds its server alive, so [`LSPClient::shutdown`]
    /// aborts them alongside the servers they answer for.
    responders: Vec<tokio::task::JoinHandle<()>>,
    next_server_id: usize,
}

impl LSPClient {
    #[must_use]
    pub fn new(config: HashMap<String, LSPConfig>, timeouts: LspTimeouts, project: &Path) -> Self {
        Self {
            config,
            timeouts,
            bridge: LspClient::new(),
            servers: HashMap::new(),
            capabilities: HashMap::new(),
            unresponsive: HashSet::new(),
            doc_states: HashMap::new(),
            responders: Vec::new(),
            project: project.to_path_buf(),
            next_server_id: 0,
        }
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
        for (_, server_id) in std::mem::take(&mut self.servers) {
            // Unregistering stops the server gracefully and drops the
            // process; failures must not keep the remaining servers alive.
            if let Err(err) = self.bridge.unregister_server(&server_id).await {
                tracing::warn!("cannot stop LSP server '{server_id}': {err}");
            }
        }
        // The responder tasks hold their server alive, so unregistering
        // alone would leave each parked on a channel that never closes.
        // Aborting reclaims them; a task that already ended ignores this.
        for responder in std::mem::take(&mut self.responders) {
            responder.abort();
        }
        // Fresh servers start empty: make sure every document is re-sent,
        // and capabilities/blacklists from the dead processes go with them.
        self.doc_states.clear();
        self.capabilities.clear();
        self.unresponsive.clear();
    }

    /// Configured server names handling `file`, sorted for determinism.
    fn server_names_for_file(&self, file: &Path) -> Vec<String> {
        let Some(extension) = file.extension().and_then(OsStr::to_str) else {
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

        // Every server's notifications ride a channel rediff owns: the
        // bridge forwards each one so the responder below can complete
        // round-trips it cannot answer itself — Volar-based servers
        // (vue-language-server and friends) proxy tsserver commands as
        // `tsserver/request` notifications and block every query until
        // a `tsserver/response` comes back.
        let (notifications_tx, mut notifications_rx) = tokio::sync::mpsc::unbounded_channel();
        let server_config = build_server_config(name, config, &root, &self.timeouts)?
            .notification_channel(notifications_tx);

        let server_id = format!("{name}-{}", self.next_server_id);
        self.next_server_id += 1;

        // Spawns the process and runs the `initialize` handshake; a failure
        // drops the (kill-on-drop) child along with it.
        let mut server = LspServer::new(server_id.clone(), server_config);
        server.start().await?;
        self.bridge
            .register_server(server_id.clone(), server)
            .await?;

        // Answer the tsserver round-trips the bridge only forwards. Nothing
        // here runs a tsserver, so every request gets a null result — the
        // server's documented "no project" fallback, which keeps it on its
        // tsconfig-less language service instead of deadlocking every file
        // it would have served.
        if let Some(server) = self.bridge.get_server(&server_id) {
            let responder = tokio::spawn(async move {
                while let Some(notification) = notifications_rx.recv().await {
                    if notification.method != "tsserver/request" {
                        continue;
                    }
                    match tsserver_request(notification.params.as_ref()) {
                        Some((id, nested)) => {
                            // The reply mirrors the request's wire shape: the
                            // two clients of this protocol speak them as a
                            // pair, and answering in the wrong one deadlocks
                            // the server.
                            let reply = if nested {
                                serde_json::json!([[id, null]])
                            } else {
                                serde_json::json!([id, null])
                            };
                            // A failing notify means the server is gone and
                            // there is nothing left to answer; `shutdown`
                            // aborts the task for the case where it simply
                            // stops receiving.
                            if server
                                .read()
                                .await
                                .notify("tsserver/response".to_string(), Some(reply))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        None => {
                            tracing::warn!("tsserver/request carries no usable id — not answering");
                        }
                    }
                }
            });
            self.responders.push(responder);
        }

        // Remember what the server advertised so unsupported queries
        // are skipped instead of sent. Unknown capabilities stay
        // permissive.
        let capabilities = match self.bridge.get_server(&server_id) {
            Some(server) => server.read().await.capabilities().await,
            None => None,
        };
        if let Some(capabilities) = capabilities {
            self.capabilities.insert(server_id.clone(), capabilities);
        } else {
            tracing::debug!("capabilities of {name} unavailable, querying permissively");
        }

        observer::report(
            observer,
            &SplitEvent::LSPServerStarted {
                server: name.to_string(),
                root,
            },
        );
        self.servers.insert(key, server_id.clone());
        Ok(server_id)
    }

    /// Whether `server_id` may be asked `check`: unknown capabilities
    /// stay permissive, a server that timed out before is never
    /// asked again.
    fn may_ask(&self, server_id: &ServerId, check: impl Fn(&ServerCapabilities) -> bool) -> bool {
        !self.unresponsive.contains(server_id) && self.capabilities.get(server_id).is_none_or(check)
    }

    /// Blacklist `server_id` when `err` is a request timeout: the
    /// bridge drops server→client requests, so some servers wait
    /// forever on an answer that never comes. Returns whether the
    /// error was a timeout.
    fn note_timeout(&mut self, server_id: &ServerId, err: &RediffError) -> bool {
        let timed_out = matches!(
            err,
            RediffError::LSPBridge(lsp_bridge::error::LspBridgeError::Lsp(
                lsp_bridge::error::LspError::Timeout { .. }
            ))
        );
        if timed_out {
            self.unresponsive.insert(server_id.clone());
        }
        timed_out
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
    /// contents come from the old ref, not the working tree. The
    /// document state left behind is the old text; the next sync of
    /// the file's on-disk text updates it, so nothing is disturbed.
    async fn definitions_from_text(
        &mut self,
        name: &str,
        file: &Path,
        text: &str,
        observer: Option<&dyn SplitObserver>,
    ) -> RediffResult<Vec<Definition>> {
        let file = self.resolve_path(file)?;
        let server_id = self.server_for(name, &file, observer).await?;
        if !self.may_ask(&server_id, ServerCapabilities::supports_document_symbol) {
            return Ok(Vec::new());
        }
        let language_id = self.language_id(name, &file);
        self.sync_text(&server_id, &file, &language_id, text)
            .await?;
        let uri = file_uri(&file)?;

        let symbols = match self
            .settling(|| async {
                self.bridge
                    .get_document_symbols(&server_id, uri.as_str())
                    .await
                    .map_err(RediffError::from)
            })
            .await
        {
            Ok(symbols) => symbols,
            Err(err) => {
                self.note_timeout(&server_id, &err);
                return Err(err);
            }
        };

        let mut definitions = Vec::new();
        flatten_document_symbols(name, &uri, &symbols, &mut definitions);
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
        if !self.may_ask(&server_id, ServerCapabilities::supports_definition) {
            return Ok(Vec::new());
        }
        let language_id = self.language_id(name, &file);
        self.sync_document(&server_id, &file, &language_id).await?;
        let uri = file_uri(&file)?;

        let response = match self
            .settling(|| async {
                self.bridge
                    .go_to_definition(&server_id, uri.as_str(), position)
                    .await
                    .map_err(RediffError::from)
            })
            .await
        {
            Ok(response) => response,
            Err(err) => {
                self.note_timeout(&server_id, &err);
                return Err(err);
            }
        };

        // The server found nothing at this position.
        let Some(response) = response else {
            return Ok(Vec::new());
        };
        Ok(match response {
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
        })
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
        if !self.may_ask(&server_id, ServerCapabilities::supports_references) {
            return Ok(Vec::new());
        }
        let language_id = self.language_id(name, &file);
        self.sync_document(&server_id, &file, &language_id).await?;
        let uri = file_uri(&file)?;

        // `include_declaration` stays off: the declaration itself is not a
        // reference.
        let locations = match self
            .settling(|| async {
                self.bridge
                    .find_references(&server_id, uri.as_str(), position, false)
                    .await
                    .map_err(RediffError::from)
            })
            .await
        {
            Ok(locations) => locations,
            Err(err) => {
                self.note_timeout(&server_id, &err);
                return Err(err);
            }
        };

        Ok(locations
            .iter()
            .map(|location| Definition::from_location(name, location))
            .collect())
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
        if !self.may_ask(&server_id, ServerCapabilities::supports_hover) {
            return Ok(None);
        }
        let language_id = self.language_id(name, &file);
        self.sync_document(&server_id, &file, &language_id).await?;
        let uri = file_uri(&file)?;

        let hover = match self
            .settling(|| async {
                self.bridge
                    .get_hover(&server_id, uri.as_str(), position)
                    .await
                    .map_err(RediffError::from)
            })
            .await
        {
            Ok(hover) => hover,
            Err(err) => {
                self.note_timeout(&server_id, &err);
                return Err(err);
            }
        };

        Ok(hover.map(|hover| HoverDocs::from_contents(&hover.contents)))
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
        self.sync_text(server_id, path, language_id, &text).await
    }

    /// Push `text` for `path` to server `server_id` unless it is
    /// unchanged since the last sync.
    async fn sync_text(
        &mut self,
        server_id: &str,
        path: &Path,
        language_id: &str,
        text: &str,
    ) -> RediffResult<()> {
        let uri = file_uri(path)?;
        let digest = Sha256::digest(text.as_bytes()).to_vec();
        let uri_str = uri.as_str().to_string();

        let state_key = (server_id.to_string(), uri.clone());
        if self
            .doc_states
            .get(&state_key)
            .is_some_and(|known| *known == digest)
        {
            return Ok(());
        }
        let synced_before = self.doc_states.insert(state_key, digest).is_some();

        if synced_before {
            self.bridge
                .update_document(server_id, &uri_str, text)
                .await?;
        } else {
            self.bridge
                .open_document(server_id, &uri_str, text, language_id)
                .await?;
        }
        Ok(())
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
                // lsp-bridge relays the server's `ContentModified` (-32801)
                // answer as this variant: pause and try again.
                Err(err)
                    if attempt < QUERY_ATTEMPTS
                        && matches!(
                            err,
                            RediffError::LSPBridge(LspBridgeError::Lsp(
                                LspError::ContentModified { .. }
                            ))
                        ) =>
                {
                    tokio::time::sleep(RETRY_DELAY).await;
                }
                result => return result,
            }
        }
    }
}

/// Build the lsp-bridge configuration for server `name` working on `root`.
///
/// The root is also advertised as the workspace folder: some servers
/// only prepare their per-workspace settings for folders listed in
/// `initialize`, and without one they treat every document as excluded.
/// The timeouts come from the client's [`LspTimeouts`].
fn build_server_config(
    name: &str,
    config: &LSPConfig,
    root: &Path,
    timeouts: &LspTimeouts,
) -> RediffResult<LspServerConfig> {
    let Some(program) = config.cmd.first() else {
        return Err(RediffError::IncorrectLSPCommand(format!(
            "{name} LSP server command is incorrect"
        )));
    };

    Ok(LspServerConfig::new()
        .command(program)
        .args(config.cmd.iter().skip(1))
        .root_path(root)
        .working_directory(root)
        .workspace_folder(root)
        .startup_timeout(timeouts.startup_timeout())
        .request_timeout(timeouts.request_timeout()))
}

/// The request id of a `tsserver/request` notification, and whether its
/// params rode nested — the shape the reply must mirror.
///
/// The two clients of this protocol speak their shapes as a pair. A
/// server driven by `vscode-languageserver-node` (the real
/// `@vue/language-server`) wraps the round-trip in an extra array: the
/// request's params are `[[id, command, args]]` — the library spreads a
/// notification's wire params as the handler's arguments — and the reply
/// it destructures is correspondingly `[[id, result]]`; a flat reply
/// reaches its handler as a bare number and crashes the destructuring,
/// leaving the server blocked forever. Hand-rolled clients (the fake
/// server in lsp-bridge's notification test, for one) speak the flat
/// `[id, command, args]` / `[id, result]` pair instead. Answering in
/// the shape the request arrived in works for both.
fn tsserver_request(params: Option<&serde_json::Value>) -> Option<(serde_json::Value, bool)> {
    let first = params?.get(0)?;
    // Nested: `[[id, command, args]]` — the id sits one level deeper.
    if let Some(id) = first.get(0) {
        return Some((id.clone(), true));
    }
    // Flat: `[id, command, args]` — the id is the first param itself.
    first.is_number().then(|| (first.clone(), false))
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

fn file_uri(path: &Path) -> RediffResult<Uri> {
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
    fn tsserver_request_recognizes_both_wire_shapes() {
        // The real @vue/language-server: params wrapped by its connection
        // library — `[[id, command, args]]`, answered `[[id, result]]`.
        let nested = serde_json::json!([[1, "_vue:projectInfo", {"file": "App.vue"}]]);
        assert_eq!(
            tsserver_request(Some(&nested)),
            Some((serde_json::json!(1), true))
        );

        // A hand-rolled client's flat `[id, command, args]`.
        let flat = serde_json::json!([2, "_vue:projectInfo", {"file": "App.vue"}]);
        assert_eq!(
            tsserver_request(Some(&flat)),
            Some((serde_json::json!(2), false))
        );

        // Garbage carries no usable id: empty params, no params, a
        // non-numeric head — all skipped rather than answered wrong.
        assert_eq!(tsserver_request(None), None);
        assert_eq!(tsserver_request(Some(&serde_json::json!([]))), None);
        assert_eq!(
            tsserver_request(Some(&serde_json::json!(["no-id-here"]))),
            None
        );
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
                    line: 0,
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

    #[test]
    fn definition_constructors_copy_uri_and_range_without_a_name() {
        let uri = file_uri(Path::new("/proj/a.txt")).unwrap();
        let location = Location {
            uri: uri.clone(),
            range: Range {
                start: Position {
                    line: 0,
                    character: 3,
                },
                end: Position {
                    line: 0,
                    character: 8,
                },
            },
        };
        let def = Definition::from_location("fake", &location);
        assert_eq!(
            (def.server.as_str(), def.uri, def.range),
            ("fake", uri.clone(), location.range)
        );
        assert_eq!((def.name, def.kind), (None, None));

        let link = LocationLink {
            target_uri: uri.clone(),
            target_range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: 2,
                    character: 1,
                },
            },
            target_selection_range: location.range,
            origin_selection_range: None,
        };
        let def = Definition::from_location_link("fake", &link);
        assert_eq!(def.range, location.range);
        assert_eq!(def.uri, uri);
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
                        Err(RediffError::LSPBridge(LspBridgeError::Lsp(
                            LspError::ContentModified {
                                message: "settling".into(),
                            },
                        )))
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
                    Err::<(), _>(RediffError::LSPBridge(LspBridgeError::Lsp(
                        LspError::ContentModified {
                            message: "settling".into(),
                        },
                    )))
                }
            })
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            RediffError::LSPBridge(LspBridgeError::Lsp(LspError::ContentModified { .. }))
        ));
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
    fn server_config_advertises_the_root_as_workspace_folder() {
        let config = LSPConfig {
            cmd: vec!["rust-analyzer".to_string()],
            file_extensions: vec!["rs".to_string()],
            root_markers: vec!["Cargo.toml".to_string()],
            language_ids: HashMap::new(),
        };

        let timeouts = LspTimeouts {
            startup_secs: 7.0,
            request_secs: 0.2,
        };
        let cfg =
            build_server_config("rust-analyzer", &config, Path::new("/repo"), &timeouts).unwrap();
        assert_eq!(cfg.workspace_folders, vec![PathBuf::from("/repo")]);
        assert_eq!(cfg.command, "rust-analyzer");
        assert_eq!(cfg.args, Vec::<String>::new());
        assert_eq!(cfg.root_path, Some(PathBuf::from("/repo")));
        // The configured timeouts ride through, fractions included.
        assert_eq!(cfg.startup_timeout, Duration::from_secs_f64(7.0));
        assert_eq!(cfg.request_timeout, Duration::from_millis(200));

        // The empty-command guard still fires.
        let empty = LSPConfig {
            cmd: vec![],
            ..config
        };
        assert!(matches!(
            build_server_config("rust-analyzer", &empty, Path::new("/repo"), &timeouts),
            Err(RediffError::IncorrectLSPCommand(_))
        ));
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

    /// A hover answer's contents as docs: markdown keeps its flag, a
    /// marked string rides plain unless it names markdown, an array's
    /// parts join into one text with the flag standing when any part
    /// carries it.
    #[test]
    fn hover_contents_become_docs() {
        let markdown = HoverDocs::from_contents(&HoverContents::Markup(lsp_types::MarkupContent {
            kind: MarkupKind::Markdown,
            value: "The **symbol**.".to_owned(),
        }));
        assert!(markdown.markdown);
        assert_eq!(markdown.text, "The **symbol**.");

        let plain = HoverDocs::from_contents(&HoverContents::Markup(lsp_types::MarkupContent {
            kind: MarkupKind::PlainText,
            value: "the symbol".to_owned(),
        }));
        assert!(!plain.markdown);
        assert_eq!(plain.text, "the symbol");

        let string = HoverDocs::from_contents(&HoverContents::Scalar(MarkedString::String(
            "a string".to_owned(),
        )));
        assert!(!string.markdown);
        assert_eq!(string.text, "a string");

        let language = HoverDocs::from_contents(&HoverContents::Scalar(
            MarkedString::LanguageString(lsp_types::LanguageString {
                language: "rust".to_owned(),
                value: "fn main() {}".to_owned(),
            }),
        ));
        assert!(!language.markdown);
        assert_eq!(language.text, "fn main() {}");

        // A marked string naming markdown rides as markdown: the hint
        // is the server's word that its text is markup.
        let marked = HoverDocs::from_contents(&HoverContents::Scalar(
            MarkedString::LanguageString(lsp_types::LanguageString {
                language: "markdown".to_owned(),
                value: "See the [docs](https://example.com).".to_owned(),
            }),
        ));
        assert!(marked.markdown);
        assert_eq!(marked.text, "See the [docs](https://example.com).");

        let array = HoverDocs::from_contents(&HoverContents::Array(vec![
            MarkedString::String("first".to_owned()),
            MarkedString::String("second".to_owned()),
        ]));
        assert!(!array.markdown);
        assert_eq!(array.text, "first\n\nsecond");

        // An array whose parts name markdown stands as markdown, and
        // the texts join in order.
        let mixed = HoverDocs::from_contents(&HoverContents::Array(vec![
            MarkedString::LanguageString(lsp_types::LanguageString {
                language: "markdown".to_owned(),
                value: "**bold** prose".to_owned(),
            }),
            MarkedString::LanguageString(lsp_types::LanguageString {
                language: "rust".to_owned(),
                value: "fn main() {}".to_owned(),
            }),
        ]));
        assert!(mixed.markdown, "any part's markdown stands");
        assert_eq!(mixed.text, "**bold** prose\n\nfn main() {}");

        let empty = HoverDocs::from_contents(&HoverContents::Array(vec![]));
        assert!(!empty.markdown);
        assert_eq!(empty.text, "");
    }

    /// Several servers' docs as one: the texts ride in order, the
    /// markdown flag stands when any answer carries it, and no docs at
    /// all merge into nothing.
    #[test]
    fn hover_docs_merge_in_order() {
        let merged = HoverDocs::merged(vec![
            HoverDocs {
                markdown: true,
                text: "first".to_owned(),
            },
            HoverDocs {
                markdown: false,
                text: "second".to_owned(),
            },
        ])
        .expect("two docs merge");
        assert!(merged.markdown, "any answer's markdown stands");
        assert_eq!(merged.text, "first\n\nsecond");

        assert!(HoverDocs::merged(vec![]).is_none(), "nothing merges");
    }
}
