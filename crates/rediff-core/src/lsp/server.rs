//! Thin JSON-RPC client over a language server's stdio (PLAN.md §8).
//!
//! No heavy framework: a child process, `Content-Length` framing, and
//! `lsp-types` message shapes. The client is strictly sequential — one
//! request in flight at a time — which keeps dispatch simple: a reader task
//! forwards inbound messages to an inbox that the waiting method consumes.

use std::path::Path;
use std::time::{Duration, Instant};

use lsp_types::request::{
    DocumentSymbolRequest, GotoDefinition, Initialize, References, Request, Shutdown,
};
use lsp_types::{
    ClientCapabilities, ClientInfo, DocumentSymbol, DocumentSymbolParams, DocumentSymbolResponse,
    GotoDefinitionParams, GotoDefinitionResponse, InitializeParams, Location, PartialResultParams,
    Position, Range, ReferenceContext, ReferenceParams, SymbolInformation, TextDocumentIdentifier,
    TextDocumentPositionParams, Uri, WindowClientCapabilities, WorkDoneProgressParams,
    WorkspaceFolder,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;

use crate::error::RediffError;
use crate::lsp::{LspClient, path_to_uri};

/// Readiness quiescence window (§8). rust-analyzer reports work through
/// `$/progress` workDoneProgress events, but no stable token means "indexed":
/// observed stages (rust-analyzer 1, 2026-12 build) are `Fetching`,
/// `Building CrateGraph`, `Building compile-time-deps`, `Roots Scanned`,
/// `Loading proc-macros`, `cachePriming` — plus later `flycheck` noise.
/// So readiness for a server that announces work is: it must stay silent
/// for this long after its last message. Reports stream densely during
/// active indexing, so silence is a solid done-signal — and unlike token
/// matching, it survives server versions drifting.
const READY_QUIET_WINDOW: Duration = Duration::from_secs(5);

/// Post-handshake grace (§8): a server that reports no progress within it —
/// silence on the progress machinery after the initialize reply — runs no
/// announced background indexing and is ready now; waiting out
/// [`READY_QUIET_WINDOW`] from such a server is pure stall. Chatter
/// (`window/logMessage`, telemetry) never counts as work. A server whose
/// first progress report arrives late only costs early queries — servers
/// queue them until loaded, so answers stay correct.
const READY_GRACE: Duration = Duration::from_millis(500);

/// Overall readiness deadline. Past it, indexing counts as timed out —
/// server-level failure, hard fail (§8 failure policy).
const READY_DEADLINE: Duration = Duration::from_secs(300);

/// Generous cap for a single query round-trip.
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);

/// Server→client requests a thin client answers with a permissive null
/// result: rust-analyzer asks `window/workDoneProgress/create` per progress
/// token; anything else gets null too — permissive beats stalling the
/// server.
const KNOWN_SERVER_REQUESTS: &[&str] = &[
    "window/workDoneProgress/create",
    "client/registerCapability",
    "client/unregisterCapability",
    "workspace/configuration",
    "workspace/diagnostic/refresh",
];

/// The concrete [`LspClient`]: a spawned server process (§8).
pub struct LspServer {
    child: Child,
    stdin: ChildStdin,
    inbox: mpsc::UnboundedReceiver<Value>,
    next_id: u64,
    initialize_id: u64,
    initialized: bool,
    /// Set when the reader task ends (stdout EOF or broken framing): the
    /// server is gone, and every later "result" would be fiction (§8:
    /// server-level failure — callers hard-fail).
    stream_dead: bool,
}

impl LspServer {
    /// Spawn `cmd` (program + args, §6) with `root` as working directory and
    /// root URI, then send the `initialize` request. Call
    /// [`LspClient::wait_ready`] before querying.
    pub async fn spawn(cmd: &[String], root: &Path) -> Result<Self, RediffError> {
        let (program, args) = cmd
            .split_first()
            .ok_or_else(|| RediffError::Lsp("`cmd` in an [[lsp]] config is empty".to_string()))?;

        let mut child = Command::new(program)
            .args(args)
            .current_dir(root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            // Server stderr noise (ra's own warnings) stays out of the run;
            // hard failures surface through the message stream instead.
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| RediffError::Lsp(format!("failed to spawn `{program}`: {err}")))?;

        let stdout = child.stdout.take().expect("stdout was piped");
        let stdin = child.stdin.take().expect("stdin was piped");
        let (tx, inbox) = mpsc::unbounded_channel();
        tokio::spawn(read_messages(stdout, tx));

        let mut server = Self {
            child,
            stdin,
            inbox,
            next_id: 0,
            initialize_id: 0,
            initialized: false,
            stream_dead: false,
        };
        server.initialize(root).await?;
        Ok(server)
    }

    /// Send `initialize` (§8: declare `window.workDoneProgress` support).
    /// The reply is consumed by [`LspClient::wait_ready`], which then sends
    /// `initialized` — the reply only means "accepting requests".
    // `root_path`/`root_uri` are deprecated in favor of `workspace_folders`,
    // but servers still consume the root URI; both are sent.
    #[allow(deprecated)]
    async fn initialize(&mut self, root: &Path) -> Result<(), RediffError> {
        let root_uri = path_to_uri(root)?;
        let folder_name = root
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        let params = InitializeParams {
            process_id: Some(std::process::id()),
            root_path: None,
            root_uri: Some(root_uri.clone()),
            initialization_options: None,
            capabilities: ClientCapabilities {
                workspace: None,
                text_document: None,
                notebook_document: None,
                window: Some(WindowClientCapabilities {
                    work_done_progress: Some(true),
                    ..Default::default()
                }),
                general: None,
                experimental: None,
            },
            trace: None,
            workspace_folders: Some(vec![WorkspaceFolder {
                uri: root_uri,
                name: folder_name,
            }]),
            client_info: Some(ClientInfo {
                name: "rediff".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            locale: None,
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
        };
        let params = to_value(&params)?;

        self.next_id += 1;
        self.initialize_id = self.next_id;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": self.initialize_id,
            "method": Initialize::METHOD,
            "params": params,
        }))
        .await
    }

    /// Write one framed message to the server's stdin.
    async fn send(&mut self, message: &Value) -> Result<(), RediffError> {
        let body = serde_json::to_vec(message)
            .map_err(|err| RediffError::Lsp(format!("failed to serialize LSP message: {err}")))?;
        let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        frame.extend_from_slice(&body);

        // A write failure means the server is gone: mark the stream so
        // callers hard-fail instead of degrading (§8).
        if self.stdin.write_all(&frame).await.is_err() || self.stdin.flush().await.is_err() {
            self.stream_dead = true;
            return Err(RediffError::Lsp(
                "failed to write to the server's stdin — the server is gone".to_string(),
            ));
        }
        Ok(())
    }

    /// Send a request and await its response, handling inbound noise
    /// (notifications, server→client requests) along the way.
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, RediffError> {
        if self.stream_dead {
            return Err(RediffError::Lsp(format!(
                "{method}: the server stream is dead"
            )));
        }
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await?;

        let deadline = Instant::now() + QUERY_TIMEOUT;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(RediffError::Lsp(format!(
                    "{method}: timed out after {}s",
                    QUERY_TIMEOUT.as_secs()
                )));
            }
            let message = match tokio::time::timeout(deadline - now, self.inbox.recv()).await {
                Err(_elapsed) => continue, // Loop top re-checks the deadline.
                Ok(None) => {
                    self.stream_dead = true;
                    return Err(RediffError::Lsp(format!(
                        "{method}: the server closed its message stream (crash?)"
                    )));
                }
                Ok(Some(message)) => message,
            };

            match classify(&message) {
                Inbound::Response { id: response_id } if response_id == id => {
                    if let Some(error) = message.get("error") {
                        return Err(RediffError::Lsp(format!("{method} failed: {error}")));
                    }
                    return Ok(message.get("result").cloned().unwrap_or(Value::Null));
                }
                Inbound::ServerRequest { id, method } => {
                    self.respond_to_server_request(&id, &method).await;
                }
                // Stale responses and notifications are irrelevant here —
                // the sequential client has nothing else in flight.
                Inbound::Notification | Inbound::Response { .. } | Inbound::Other => {}
            }
        }
    }

    /// Handle one inbound message outside of [`LspServer::call`]: complete
    /// the handshake, answer server requests.
    async fn process(&mut self, message: &Value) -> Result<(), RediffError> {
        match classify(message) {
            Inbound::ServerRequest { id, method } => {
                self.respond_to_server_request(&id, &method).await;
                Ok(())
            }
            Inbound::Response { id } if !self.initialized && id == self.initialize_id => {
                if let Some(error) = message.get("error") {
                    return Err(RediffError::Lsp(format!("initialize failed: {error}")));
                }
                self.initialized = true;
                self.send(&json!({
                    "jsonrpc": "2.0",
                    "method": "initialized",
                    "params": null,
                }))
                .await
            }
            Inbound::Notification | Inbound::Response { .. } | Inbound::Other => Ok(()),
        }
    }

    /// Permissive null reply to a server→client request (§8: thin client).
    async fn respond_to_server_request(&mut self, id: &Value, method: &str) {
        if !KNOWN_SERVER_REQUESTS.contains(&method) {
            tracing::warn!(method, "unexpected LSP server request — answering null");
        }
        let _ = self
            .send(&json!({ "jsonrpc": "2.0", "id": id, "result": null }))
            .await;
    }
}

impl LspClient for LspServer {
    async fn wait_ready(&mut self) -> Result<(), RediffError> {
        let deadline = Instant::now() + READY_DEADLINE;
        let mut last_activity: Option<Instant> = None;
        // When the initialize reply landed, and whether the server reported
        // progress: progress switches readiness to the quiescence window;
        // its absence keeps the grace short path.
        let mut handshook: Option<Instant> = None;
        let mut announced_work = false;

        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(RediffError::Lsp(if self.initialized {
                    format!(
                        "indexing timeout: the server did not go quiet within {}s of its last message (§8)",
                        READY_DEADLINE.as_secs()
                    )
                } else {
                    format!(
                        "initialize timeout: the server did not answer within {}s (§8)",
                        READY_DEADLINE.as_secs()
                    )
                }));
            }

            // Handshake first: block on messages until `initialize` is
            // answered. Only then do the readiness clocks matter.
            let wait = match (self.initialized, handshook, announced_work, last_activity) {
                (true, Some(handshake), false, _) => {
                    // No progress reported since the handshake: the grace
                    // says ready.
                    let silent = now.saturating_duration_since(handshake);
                    if silent >= READY_GRACE {
                        return Ok(());
                    }
                    READY_GRACE
                        .saturating_sub(silent)
                        .min(deadline.saturating_duration_since(now))
                }
                (true, Some(_), true, Some(last)) => {
                    let quiet = now.saturating_duration_since(last);
                    if quiet >= READY_QUIET_WINDOW {
                        return Ok(());
                    }
                    READY_QUIET_WINDOW
                        .saturating_sub(quiet)
                        .min(deadline.saturating_duration_since(now))
                }
                _ => deadline.saturating_duration_since(now),
            };

            match tokio::time::timeout(wait, self.inbox.recv()).await {
                // Timeout: loop top re-evaluates the readiness clocks.
                Err(_elapsed) => {}
                Ok(None) => {
                    self.stream_dead = true;
                    return Err(RediffError::Lsp(
                        "the server closed its message stream before readiness (crash?)"
                            .to_string(),
                    ));
                }
                Ok(Some(message)) => {
                    last_activity = Some(Instant::now());
                    self.process(&message).await?;
                    if self.initialized && handshook.is_none() {
                        handshook = Some(Instant::now());
                    }
                    if announces_work(&message) {
                        announced_work = true;
                    }
                }
            }
        }
    }

    async fn document_symbol(&mut self, uri: &Uri) -> Result<Vec<SymbolInformation>, RediffError> {
        let params = to_value(&DocumentSymbolParams {
            text_document: TextDocumentIdentifier::new(uri.clone()),
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
            partial_result_params: PartialResultParams {
                partial_result_token: None,
            },
        })?;
        let result = self.call(DocumentSymbolRequest::METHOD, params).await?;
        let response: Option<DocumentSymbolResponse> =
            serde_json::from_value(result).map_err(|err| {
                RediffError::Lsp(format!("unexpected documentSymbol response: {err}"))
            })?;
        Ok(match response {
            None => Vec::new(),
            Some(DocumentSymbolResponse::Flat(symbols)) => symbols,
            // Hierarchical support isn't declared (§8 capabilities), so the
            // server should answer flat; flatten defensively anyway.
            Some(DocumentSymbolResponse::Nested(tree)) => flatten_symbol_tree(&tree, uri),
        })
    }

    async fn references(
        &mut self,
        uri: &Uri,
        position: Position,
    ) -> Result<Vec<Location>, RediffError> {
        let params = to_value(&ReferenceParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier::new(uri.clone()),
                position,
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
            partial_result_params: PartialResultParams {
                partial_result_token: None,
            },
            context: ReferenceContext {
                include_declaration: true,
            },
        })?;
        let result = self.call(References::METHOD, params).await?;
        let locations: Option<Vec<Location>> = serde_json::from_value(result)
            .map_err(|err| RediffError::Lsp(format!("unexpected references response: {err}")))?;
        Ok(locations.unwrap_or_default())
    }

    async fn definition(
        &mut self,
        uri: &Uri,
        position: Position,
    ) -> Result<Option<(Uri, Range)>, RediffError> {
        let params = to_value(&GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier::new(uri.clone()),
                position,
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
            partial_result_params: PartialResultParams {
                partial_result_token: None,
            },
        })?;
        let result = self.call(GotoDefinition::METHOD, params).await?;
        let response: Option<GotoDefinitionResponse> = serde_json::from_value(result)
            .map_err(|err| RediffError::Lsp(format!("unexpected definition response: {err}")))?;
        Ok(match response {
            None => None,
            Some(GotoDefinitionResponse::Scalar(location)) => Some((location.uri, location.range)),
            // Multiple targets are rare; the thin client takes the first.
            Some(GotoDefinitionResponse::Array(locations)) => {
                locations.first().map(|l| (l.uri.clone(), l.range))
            }
            Some(GotoDefinitionResponse::Link(links)) => links
                .first()
                .map(|link| (link.target_uri.clone(), link.target_range)),
        })
    }

    fn stream_healthy(&self) -> bool {
        !self.stream_dead
    }

    async fn shutdown(&mut self) {
        // Best effort: ask, say goodbye, reap. `kill_on_drop` covers the rest.
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.call(Shutdown::METHOD, Value::Null),
        )
        .await;
        let _ = self
            .send(&json!({ "jsonrpc": "2.0", "method": "exit", "params": null }))
            .await;
        let _ = self.child.wait().await;
    }
}

/// What kind of inbound JSON-RPC message this is. Our request ids are
/// numeric, so responses to them classify cleanly.
enum Inbound {
    /// A notification (`$/progress`, `window/logMessage`, …).
    Notification,
    /// The server asks us something (`window/workDoneProgress/create`, …).
    ServerRequest { id: Value, method: String },
    /// A reply to one of our numeric request ids.
    Response { id: u64 },
    /// Anything else (string ids, malformed shapes): ignore.
    Other,
}

fn classify(message: &Value) -> Inbound {
    let id = message.get("id");
    let method = message.get("method").and_then(Value::as_str);
    match (id, method) {
        (Some(id), Some(method)) => Inbound::ServerRequest {
            id: id.clone(),
            method: method.to_string(),
        },
        (Some(id), None) => id
            .as_u64()
            .map_or(Inbound::Other, |id| Inbound::Response { id }),
        (None, Some(_)) => Inbound::Notification,
        (None, None) => Inbound::Other,
    }
}

/// Does this message report background work (§8)? Only the progress
/// machinery counts — `$/progress` reports and the progress-create request.
/// Chatter (`window/logMessage`, telemetry) must never count: it would
/// keep resetting the readiness clocks from servers that announce no
/// indexing at all.
fn announces_work(message: &Value) -> bool {
    message
        .get("method")
        .and_then(Value::as_str)
        .is_some_and(|method| method == "$/progress" || method == "window/workDoneProgress/create")
}

/// Read `Content-Length`-framed JSON-RPC messages from the server's stdout
/// and forward them to the inbox. Any framing or parse failure ends the
/// stream — a server whose bytes can't be trusted is a server-level failure
/// (§8), detected via the closed inbox.
async fn read_messages(stdout: ChildStdout, tx: mpsc::UnboundedSender<Value>) {
    let mut reader = BufReader::new(stdout);
    loop {
        // Header lines until the blank separator.
        let mut content_length = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.is_err() {
                return;
            }
            if line.is_empty() {
                return; // EOF: the server exited.
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            let Some((name, value)) = trimmed.split_once(':') else {
                continue;
            };
            if name.eq_ignore_ascii_case("content-length") {
                match value.trim().parse::<usize>() {
                    Ok(length) => content_length = Some(length),
                    Err(_) => return,
                }
            }
        }
        let Some(length) = content_length else { return };

        let mut body = vec![0u8; length];
        if reader.read_exact(&mut body).await.is_err() {
            return;
        }
        match serde_json::from_slice::<Value>(&body) {
            Ok(message) => {
                if tx.send(message).is_err() {
                    return; // Receiver gone.
                }
            }
            Err(_) => return, // Unparseable body: framing is out of sync.
        }
    }
}

/// Flatten a hierarchical `documentSymbol` tree into the flat list the trait
/// exposes.
fn flatten_symbol_tree(tree: &[DocumentSymbol], uri: &Uri) -> Vec<SymbolInformation> {
    fn collect(symbols: &[DocumentSymbol], uri: &Uri, out: &mut Vec<SymbolInformation>) {
        for symbol in symbols {
            // `deprecated` is legacy in lsp-types (tags replaced it), but the
            // struct literal still requires the field.
            #[allow(deprecated)]
            out.push(SymbolInformation {
                name: symbol.name.clone(),
                kind: symbol.kind,
                tags: None,
                deprecated: None,
                container_name: None,
                location: Location {
                    uri: uri.clone(),
                    range: symbol.range,
                },
            });
            if let Some(children) = &symbol.children {
                collect(children, uri, out);
            }
        }
    }

    let mut out = Vec::new();
    collect(tree, uri, &mut out);
    out
}

fn to_value<T: serde::Serialize>(value: &T) -> Result<Value, RediffError> {
    serde_json::to_value(value)
        .map_err(|err| RediffError::Lsp(format!("failed to serialize LSP params: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_progress_messages_announce_work() {
        // The progress machinery reports work…
        assert!(announces_work(
            &json!({ "method": "$/progress", "params": {} })
        ));
        assert!(announces_work(&json!({
            "id": 5,
            "method": "window/workDoneProgress/create"
        })));
        // …chatter and replies never do: they must not keep the readiness
        // clocks alive for servers that announce no indexing (pyright's
        // startup logMessages are the canonical chatter).
        assert!(!announces_work(&json!({
            "method": "window/logMessage",
            "params": {}
        })));
        assert!(!announces_work(&json!({ "id": 1, "result": null })));
    }
}
