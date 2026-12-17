//! Thin JSON-RPC client over a language server's stdio.
//!
//! No heavy framework: a child process, `Content-Length` framing, and
//! `lsp-types` message shapes. The client pipelines — any number of
//! requests in flight at once — with a dispatcher task owning the inbound
//! stream: replies route to their waiting callers by JSON-RPC id,
//! server→client requests get a permissive null answer, and everything
//! else feeds the readiness watcher's activity clock.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use lsp_types::request::{
    DocumentSymbolRequest, GotoDefinition, Initialize, References, Request, Shutdown,
};
use lsp_types::{
    ClientCapabilities, ClientInfo, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    DocumentSymbol, DocumentSymbolParams, DocumentSymbolResponse, GotoDefinitionParams,
    GotoDefinitionResponse, InitializeParams, Location, PartialResultParams, Position, Range,
    ReferenceContext, ReferenceParams, SymbolInformation, TextDocumentIdentifier, TextDocumentItem,
    TextDocumentPositionParams, Uri, WindowClientCapabilities, WorkDoneProgressParams,
    WorkspaceFolder,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::error::RediffError;
use crate::lsp::{LspClient, path_to_uri};

/// Readiness quiescence window. rust-analyzer reports work through
/// `$/progress` workDoneProgress events, but no stable token means "indexed":
/// observed stages (rust-analyzer 1, 2026-12 build) are `Fetching`,
/// `Building CrateGraph`, `Building compile-time-deps`, `Roots Scanned`,
/// `Loading proc-macros`, `cachePriming` — plus later `flycheck` noise.
/// So readiness for a server that announces work is: it must stay silent
/// for this long after its last message. Reports stream densely during
/// active indexing, so silence is a solid done-signal — and unlike token
/// matching, it survives server versions drifting.
const READY_QUIET_WINDOW: Duration = Duration::from_secs(5);

/// Post-handshake grace: a server that reports no progress within it —
/// silence on the progress machinery after the initialize reply — runs no
/// announced background indexing and is ready now; waiting out
/// [`READY_QUIET_WINDOW`] from such a server is pure stall. Chatter
/// (`window/logMessage`, telemetry) never counts as work. A server whose
/// first progress report arrives late only costs early queries — servers
/// queue them until loaded, so answers stay correct.
const READY_GRACE: Duration = Duration::from_millis(500);

/// Overall readiness deadline. Past it, indexing counts as timed out —
/// server-level failure, hard fail.
const READY_DEADLINE: Duration = Duration::from_secs(300);

/// Generous cap for a single query round-trip.
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);

/// Grace for a server to exit after `shutdown`/`exit` before rediff kills
/// it. Servers that honour `exit` leave in milliseconds; the terraform-ls
/// family answers it but keeps running until stdin EOF — a handle the
/// dispatcher holds — so an unbounded reap would hang the run forever.
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// Hard cap on one inbound frame body. A server claiming a huge
/// `Content-Length` must not be able to make rediff allocate it blindly —
/// legitimate LSP bodies (symbol tables of real files) stay far below.
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Hard cap on one header line: framing metadata is short, and a server
/// streaming an endless one must not be able to grow rediff's memory
/// without bound.
const MAX_HEADER_LINE: usize = 8 * 1024;

/// JSON-RPC "Method not found": the server never implemented the method.
const METHOD_NOT_FOUND: i64 = -32601;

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

/// A message the readiness watcher hears about, stamped at arrival: the
/// quiescence clocks run on arrival times, not on whenever the watcher gets
/// around to processing them. `is_work` marks the progress machinery;
/// chatter never counts.
struct WorkEvent {
    at: Instant,
    is_work: bool,
}

/// The concrete [`LspClient`]: a spawned server process.
///
/// Internally concurrent: callers share `&self` and any number of requests
/// can be in flight — the dispatcher routes each reply to the call that
/// asked for it. Locks are never nested, and stdin writes are the only
/// awaits held under a lock: frames must not interleave.
pub struct LspServer {
    /// The server process, locked only for the shutdown reap.
    child: Mutex<Child>,
    /// The server's stdin, shared with the dispatcher so its null answers
    /// to server→client requests never interleave with callers' frames.
    stdin: Arc<Mutex<ChildStdin>>,
    /// In-flight requests: request id → the caller's response channel. The
    /// dispatcher removes an entry as it routes the reply; a call that
    /// times out removes its own. An entry whose task was cancelled
    /// mid-await leaks until the server dies — bounded by the server's
    /// lifetime, and cancellation only happens on the fail-fast path, where
    /// the server is dying anyway.
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    /// Numbers requests from 1; see [`LspServer::dispatch_request`].
    next_id: AtomicU64,
    /// The `initialize` reply receiver, stashed for [`LspServer::wait_ready`].
    initialize_rx: Mutex<Option<oneshot::Receiver<Value>>>,
    /// The dispatcher's message tap, stashed for [`LspServer::wait_ready`].
    readiness_rx: Mutex<Option<mpsc::UnboundedReceiver<WorkEvent>>>,
    /// Set when the inbound stream ends (stdout EOF, broken framing) or a
    /// stdin write fails: the server is gone, and every later "result"
    /// would be fiction — queries fail as server-level failures; startup
    /// reads the same failures as a failed start and degrades.
    stream_dead: Arc<AtomicBool>,
}

impl LspServer {
    /// Spawn `cmd` (program + args) with `root` as working directory and
    /// root URI, then send the `initialize` request. Call
    /// [`LspServer::wait_ready`] before querying.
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

        let pending = Arc::new(Mutex::new(HashMap::new()));
        let stdin = Arc::new(Mutex::new(stdin));
        let stream_dead = Arc::new(AtomicBool::new(false));
        let (work_tx, work_rx) = mpsc::unbounded_channel();
        tokio::spawn(dispatch_messages(
            stdout,
            Arc::clone(&stdin),
            Arc::clone(&pending),
            work_tx,
            Arc::clone(&stream_dead),
        ));

        let server = Self {
            child: Mutex::new(child),
            stdin,
            pending,
            next_id: AtomicU64::new(0),
            initialize_rx: Mutex::new(None),
            readiness_rx: Mutex::new(Some(work_rx)),
            stream_dead,
        };
        server.initialize(root).await?;
        Ok(server)
    }

    /// Send `initialize` (declaring `window.workDoneProgress` support). The
    /// reply is stashed for [`LspServer::wait_ready`], which then sends
    /// `initialized` — the reply only means "accepting requests".
    // `root_path`/`root_uri` are deprecated in favor of `workspace_folders`,
    // but servers still consume the root URI; both are sent.
    #[allow(deprecated)]
    async fn initialize(&self, root: &Path) -> Result<(), RediffError> {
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
                // Kept: redundant under `-p rediff-core` alone, but required
                // when the workspace unifies `lsp-types/proposed` on (the
                // `offset_encoding` field then appears).
                ..Default::default()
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

        let (_, rx) = self.dispatch_request(Initialize::METHOD, params).await?;
        *self.initialize_rx.lock().await = Some(rx);
        Ok(())
    }

    /// Register an outbound request — its id goes into the pending map so
    /// the dispatcher can route the reply — and write it to the server's
    /// stdin. Returns the request id and the reply receiver. Callers own
    /// the receiver: [`LspServer::call`] drops its registration on timeout;
    /// the `initialize` receiver is stashed for [`LspServer::wait_ready`].
    async fn dispatch_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(u64, oneshot::Receiver<Value>), RediffError> {
        if self.stream_dead.load(Ordering::Relaxed) {
            return Err(RediffError::Lsp(format!(
                "{method}: the server stream is dead"
            )));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        if let Err(err) = self
            .send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }))
            .await
        {
            // The request never went out: unregister it so a reply for this
            // id can't reach anyone else later.
            self.pending.lock().await.remove(&id);
            return Err(err);
        }
        Ok((id, rx))
    }

    /// Write one framed message to the server's stdin.
    async fn send(&self, message: &Value) -> Result<(), RediffError> {
        if let Err(err) = write_frame(&self.stdin, message).await {
            // A write failure means the server is gone: mark the stream so
            // queries fail as server-level failures instead of degrading.
            self.stream_dead.store(true, Ordering::Relaxed);
            return Err(err);
        }
        Ok(())
    }

    /// Send one notification (no id, no reply awaited): `textDocument/
    /// didOpen`, `textDocument/didClose`, `initialized`. A dead stream
    /// fails the same way a request's write does.
    async fn notify(&self, method: &str, params: Value) -> Result<(), RediffError> {
        if self.stream_dead.load(Ordering::Relaxed) {
            return Err(RediffError::Lsp(format!(
                "{method}: the server stream is dead"
            )));
        }
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .await
    }

    /// Send a request and await its response. Other callers' requests may
    /// be in flight; inbound noise never reaches here — the dispatcher
    /// routes replies by id and answers server→client requests itself.
    async fn call(&self, method: &str, params: Value) -> Result<Value, RediffError> {
        let (id, rx) = self.dispatch_request(method, params).await?;
        match tokio::time::timeout(QUERY_TIMEOUT, rx).await {
            Err(_elapsed) => {
                // The deadline passed: unregister the request so a late
                // reply can't reach anyone, and fail the call.
                self.pending.lock().await.remove(&id);
                Err(RediffError::Lsp(format!(
                    "{method}: timed out after {}s",
                    QUERY_TIMEOUT.as_secs()
                )))
            }
            Ok(Err(_cancelled)) => {
                // The dispatcher dropped the sender without sending: the
                // inbound stream ended first.
                self.stream_dead.store(true, Ordering::Relaxed);
                Err(RediffError::Lsp(format!(
                    "{method}: the server closed its message stream (crash?)"
                )))
            }
            Ok(Ok(message)) => {
                let Some(error) = message.get("error") else {
                    return Ok(message.get("result").cloned().unwrap_or(Value::Null));
                };
                // -32601: the server never implemented this method — taplo,
                // for instance, registers no definition or references
                // handler. That is a capability gap, not a failed query:
                // answer as if the server had nothing, so the analysis
                // degrades for that capability instead of warning per line.
                if method_not_found(&message) {
                    tracing::debug!("{method} is not implemented by the server — answering empty");
                    return Ok(Value::Null);
                }
                Err(RediffError::Lsp(format!("{method} failed: {error}")))
            }
        }
    }

    /// Block until the server considers the workspace indexed.
    ///
    /// Readiness is quiescence-based: no stable "indexing finished"
    /// progress token exists across rust-analyzer versions, so the server
    /// must simply go quiet for a while after the `initialize` reply.
    ///
    /// Server-level failure (crash, deadline past fallback) ⇒ `Err` — at
    /// startup that is a failed start: the caller degrades the group to
    /// standalone candidates. Only a stream that dies mid-analysis
    /// hard-fails the run.
    pub async fn wait_ready(&self) -> Result<(), RediffError> {
        let deadline = Instant::now() + READY_DEADLINE;

        // One `wait_ready` per server: the stashed receivers are taken
        // once, and a second call fails fast instead of watching nothing.
        let Some(initialize) = self.initialize_rx.lock().await.take() else {
            return Err(RediffError::Lsp(
                "`wait_ready` called more than once".to_string(),
            ));
        };
        let Some(mut events) = self.readiness_rx.lock().await.take() else {
            return Err(RediffError::Lsp(
                "`wait_ready` called more than once".to_string(),
            ));
        };

        // Handshake first: block on the `initialize` reply. Only then do
        // the readiness clocks matter.
        match tokio::time::timeout(
            deadline.saturating_duration_since(Instant::now()),
            initialize,
        )
        .await
        {
            Err(_elapsed) => {
                return Err(RediffError::Lsp(format!(
                    "initialize timeout: the server did not answer within {}s",
                    READY_DEADLINE.as_secs()
                )));
            }
            Ok(Err(_cancelled)) => {
                // The dispatcher dropped the sender: the stream ended
                // before the reply landed.
                self.stream_dead.store(true, Ordering::Relaxed);
                return Err(RediffError::Lsp(
                    "the server closed its message stream before readiness (crash?)".to_string(),
                ));
            }
            Ok(Ok(message)) => {
                if let Some(error) = message.get("error") {
                    return Err(RediffError::Lsp(format!("initialize failed: {error}")));
                }
            }
        }

        // The reply only means "accepting requests": say so, then watch for
        // quiescence. Messages the server sent during the handshake are
        // already buffered in the tap.
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "initialized",
            "params": null,
        }))
        .await?;

        let handshook = Instant::now();
        // Whether the server reported progress: progress switches readiness
        // to the quiescence window; its absence keeps the grace short path.
        let mut announced_work = false;
        let mut last_activity: Option<Instant> = None;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(RediffError::Lsp(format!(
                    "indexing timeout: the server did not go quiet within {}s of its last message",
                    READY_DEADLINE.as_secs()
                )));
            }

            let wait = match (announced_work, last_activity) {
                // No progress reported since the handshake: the grace says
                // ready.
                (false, _) => {
                    let silent = now.saturating_duration_since(handshook);
                    if silent >= READY_GRACE {
                        return Ok(());
                    }
                    READY_GRACE
                        .saturating_sub(silent)
                        .min(deadline.saturating_duration_since(now))
                }
                // Work announced: ready once the server stays silent for
                // the quiescence window.
                (true, Some(last)) => {
                    let quiet = now.saturating_duration_since(last);
                    if quiet >= READY_QUIET_WINDOW {
                        return Ok(());
                    }
                    READY_QUIET_WINDOW
                        .saturating_sub(quiet)
                        .min(deadline.saturating_duration_since(now))
                }
                // Announced work without a timestamp is unreachable — every
                // event carries one — but watch the deadline rather than
                // spin.
                (true, None) => deadline.saturating_duration_since(now),
            };

            match tokio::time::timeout(wait, events.recv()).await {
                // Timeout: loop top re-evaluates the readiness clocks.
                Err(_elapsed) => {}
                Ok(None) => {
                    return Err(RediffError::Lsp(
                        "the server closed its message stream before readiness (crash?)"
                            .to_string(),
                    ));
                }
                Ok(Some(event)) => {
                    last_activity = Some(event.at);
                    if event.is_work {
                        announced_work = true;
                    }
                }
            }
        }
    }

    /// Best-effort graceful shutdown (`shutdown` request, `exit`
    /// notification).
    pub async fn shutdown(&self) {
        // Best effort: ask, say goodbye, reap. `kill_on_drop` covers the
        // rest — as long as the reap below returns.
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.call(Shutdown::METHOD, Value::Null),
        )
        .await;
        let _ = self
            .send(&json!({ "jsonrpc": "2.0", "method": "exit", "params": null }))
            .await;
        // `exit` is a promise some servers don't keep: the terraform-ls
        // family stops its session but lives on until stdin EOF — which
        // the dispatcher's handle prevents. Give them [`EXIT_GRACE`] to
        // leave, then kill: an orphaned server would outlive the run.
        let mut child = self.child.lock().await;
        if tokio::time::timeout(EXIT_GRACE, child.wait())
            .await
            .is_err()
        {
            let _ = child.kill().await;
            let _ = child.wait().await;
            drop(child);
        }
    }
}

impl LspClient for LspServer {
    async fn document_symbol(&self, uri: &Uri) -> Result<Vec<SymbolInformation>, RediffError> {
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
            // Hierarchical support isn't declared in the client capabilities,
            // so the server should answer flat; flatten defensively anyway.
            Some(DocumentSymbolResponse::Nested(tree)) => flatten_symbol_tree(&tree, uri),
        })
    }

    async fn references(
        &self,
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
        &self,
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

    async fn did_open(&self, uri: &Uri, language_id: &str, text: &str) -> Result<(), RediffError> {
        let params = to_value(&DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: language_id.to_string(),
                version: 1,
                text: text.to_string(),
            },
        })?;
        self.notify("textDocument/didOpen", params).await
    }

    async fn did_close(&self, uri: &Uri) {
        // Best effort: cleanup only, everything the file needed has been
        // resolved by now. A write failure means the server is gone — its
        // `kill_on_drop` reap takes it from there.
        let params = DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier::new(uri.clone()),
        };
        let Ok(params) = to_value(&params) else {
            return;
        };
        let _ = self.notify("textDocument/didClose", params).await;
    }

    fn stream_healthy(&self) -> bool {
        !self.stream_dead.load(Ordering::Relaxed)
    }
}

/// What kind of inbound JSON-RPC message this is. Our request ids are
/// numeric, so responses to them classify cleanly.
#[derive(Debug)]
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

/// Does this message report background work? Only the progress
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

/// True when the server answered -32601 "Method not found" — it never
/// implemented the method at all (a capability gap, not a failed query).
fn method_not_found(message: &Value) -> bool {
    message
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_i64)
        == Some(METHOD_NOT_FOUND)
}

/// Serialize, frame, and write one message to the server's stdin. The lock
/// is held across the write by design: frames must not interleave, callers
/// and the dispatcher share the pipe — and no other lock is ever taken
/// while holding it.
async fn write_frame(stdin: &Mutex<ChildStdin>, message: &Value) -> Result<(), RediffError> {
    let body = serde_json::to_vec(message)
        .map_err(|err| RediffError::Lsp(format!("failed to serialize LSP message: {err}")))?;
    let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    frame.extend_from_slice(&body);

    {
        let mut stdin = stdin.lock().await;
        if stdin.write_all(&frame).await.is_err() || stdin.flush().await.is_err() {
            return Err(RediffError::Lsp(
                "failed to write to the server's stdin — the server is gone".to_string(),
            ));
        }
        // The lock is released as soon as the frame is on its way — the
        // next writer queues up behind it.
        drop(stdin);
    }
    Ok(())
}

/// Permissive null reply to a server→client request (the thin-client
/// policy): permissive beats stalling the server.
async fn respond_with_null(stdin: &Mutex<ChildStdin>, id: &Value) -> Result<(), RediffError> {
    write_frame(
        stdin,
        &json!({ "jsonrpc": "2.0", "id": id, "result": null }),
    )
    .await
}

/// Run the dispatcher until the inbound stream ends. Every exit from
/// [`read_and_dispatch`] is a stream failure (stdout EOF, broken framing,
/// an unparseable body, a dead stdin): once it returns, mark the stream
/// dead and release every waiter — calls fail with "the server closed its
/// message stream" instead of hanging until their deadline. The watcher's
/// channel drops with this frame, failing `wait_ready` instead of letting
/// it wait out the deadline.
async fn dispatch_messages(
    stdout: ChildStdout,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    work_tx: mpsc::UnboundedSender<WorkEvent>,
    stream_dead: Arc<AtomicBool>,
) {
    read_and_dispatch(stdout, stdin, &pending, &work_tx).await;
    stream_dead.store(true, Ordering::Relaxed);
    pending.lock().await.clear();
}

/// Read `Content-Length`-framed JSON-RPC messages from the server's stdout
/// and dispatch them: replies route to the waiting call by id, server→client
/// requests get a permissive null answer, and everything else feeds the
/// readiness watcher. Any framing or parse failure ends the stream — a
/// claimed frame past [`MAX_FRAME_BYTES`], an endless header line, a
/// malformed body — a server whose bytes can't be trusted is a
/// server-level failure, detected by the caller's cleanup.
async fn read_and_dispatch(
    stdout: ChildStdout,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: &Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    work_tx: &mpsc::UnboundedSender<WorkEvent>,
) {
    let mut reader = BufReader::new(stdout);
    loop {
        // Header lines until the blank separator.
        let mut content_length = None;
        loop {
            let mut line = String::new();
            // Bounded read: an endless header line must not be able to
            // grow the buffer without limit — past the cap the stream is
            // broken or hostile, and ends here.
            let read = (&mut reader)
                .take(MAX_HEADER_LINE as u64 + 1)
                .read_line(&mut line)
                .await;
            if read.is_err() || line.len() > MAX_HEADER_LINE {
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
                // A claimed length past the cap is never allocated.
                match value.trim().parse::<usize>() {
                    Ok(length) if length <= MAX_FRAME_BYTES => content_length = Some(length),
                    _ => return,
                }
            }
        }
        let Some(length) = content_length else { return };

        let mut body = vec![0u8; length];
        if reader.read_exact(&mut body).await.is_err() {
            return;
        }
        let Ok(message) = serde_json::from_slice::<Value>(&body) else {
            return; // Unparseable body: framing is out of sync.
        };

        match classify(&message) {
            Inbound::Response { id } => {
                let mut pending = pending.lock().await;
                if let Some(sender) = pending.remove(&id) {
                    // A receiver gone means the call timed out or was
                    // cancelled: the send fails and the stale reply is
                    // dropped — nobody is waiting for it.
                    let _ = sender.send(message);
                }
                // No entry for this id: the call already gave up. Nothing
                // to route the reply to.
            }
            Inbound::ServerRequest { id, method } => {
                if !KNOWN_SERVER_REQUESTS.contains(&method.as_str()) {
                    tracing::warn!(method = %method, "unexpected LSP server request — answering null");
                }
                if respond_with_null(&stdin, &id).await.is_err() {
                    return; // The stdin is gone: the stream is over.
                }
                let _ = work_tx.send(WorkEvent {
                    at: Instant::now(),
                    is_work: announces_work(&message),
                });
            }
            Inbound::Notification | Inbound::Other => {
                // Everything that isn't a routed reply feeds the readiness
                // watcher's activity clock; only the progress machinery
                // counts as work.
                let _ = work_tx.send(WorkEvent {
                    at: Instant::now(),
                    is_work: announces_work(&message),
                });
            }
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

    #[test]
    fn classify_separates_replies_from_noise() {
        // A reply to one of our numeric ids routes by id…
        assert!(matches!(
            classify(&json!({ "id": 7, "result": null })),
            Inbound::Response { id: 7 }
        ));
        // …a server→client request carries both…
        match classify(&json!({ "id": 3, "method": "window/workDoneProgress/create" })) {
            Inbound::ServerRequest { method, .. } => {
                assert_eq!(method, "window/workDoneProgress/create");
            }
            other => panic!("expected a server request, got {other:?}"),
        }
        // …a notification has only a method…
        assert!(matches!(
            classify(&json!({ "method": "$/progress" })),
            Inbound::Notification
        ));
        // String ids and malformed shapes are ignorable.
        assert!(matches!(
            classify(&json!({ "id": "abc", "result": null })),
            Inbound::Other
        ));
        assert!(matches!(classify(&json!({})), Inbound::Other));
    }

    #[test]
    fn method_not_found_recognizes_only_the_jsonrpc_code() {
        // The exact answer a server without the method gives (taplo has no
        // definition/references handlers): a capability gap, degraded
        // silently — not a per-line warning.
        assert!(method_not_found(&json!({
            "error": { "code": -32601, "message": "Method not found" }
        })));
        // Any other error code — including a stringly-typed one — is a
        // regular failure the callers warn about.
        assert!(!method_not_found(&json!({
            "error": { "code": -32602, "message": "Invalid params" }
        })));
        assert!(!method_not_found(&json!({
            "error": { "code": "-32601", "message": "Method not found" }
        })));
        assert!(!method_not_found(&json!({ "result": null })));
    }
}
