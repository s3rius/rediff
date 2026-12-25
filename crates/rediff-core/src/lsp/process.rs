//! rediff's own owner of a language-server subprocess.
//!
//! This replaces lsp-bridge's `LspProcess`. It keeps the parts of that
//! design worth keeping — it owns the spawned [`Child`], pumps the protocol
//! through dedicated tasks, forwards every server notification to the
//! application, and reaps the child on drop without waiting on a runtime —
//! and fixes the one that matters: lsp-bridge pipes the server's stderr and
//! never reads it, so a server that writes more than the pipe buffer (~64KB)
//! to stderr deadlocks forever. `tofu-ls` logs to stderr, which is exactly
//! how it hung. [`LspProcess`] drains stderr into [`tracing`] as it goes.
//!
//! The protocol is [async-lsp]: a `MainLoop` task pumps the child's
//! stdin/stdout (bridged from tokio IO with `tokio-util`), and a
//! [`ServerSocket`] handle it returns drives the exchange.
//!
//! # A version-agnostic boundary
//!
//! async-lsp is pinned to lsp-types 0.95 while the rest of rediff speaks 0.97,
//! and the two `Uri` types are incompatible. The LSP wire format is identical
//! across them, so [`LspProcess`] never exposes an lsp-types value: every
//! method takes plain Rust (`&str`, `u32`, `&Path`) or `serde_json::Value`,
//! builds the request as JSON, and hands the raw JSON answer back. The 0.95
//! types stay an internal detail; [`LSPClient`] deserializes the JSON into
//! whatever lsp-types it uses. The typed socket calls go through the small
//! `Value`-parametrised request/notification wrappers below.
//!
//! [`LSPClient`]: crate::lsp::LSPClient

use std::{
    collections::HashMap,
    ops::ControlFlow,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::Duration,
};

use async_lsp::{
    AnyNotification, AnyRequest, ErrorCode, MainLoop, ResponseError, ServerSocket,
    lsp_types::{notification::Notification, request::Request},
    router::Router,
};
use serde_json::{Value, json};
use tokio::{
    io::AsyncBufReadExt,
    process::{Child, Command},
    sync::mpsc,
    task::JoinHandle,
    time::timeout,
};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tracing::{debug, warn};

use crate::{
    config::LspTimeouts,
    error::{RediffError, RediffResult},
};

// One wrapper per LSP method rediff speaks, each carrying `Value` params and
// result so no lsp-types version crosses the boundary. The method name is the
// only thing these add over raw JSON: async-lsp's typed socket keys on it.
macro_rules! value_request {
    ($name:ident, $method:expr) => {
        struct $name;
        impl Request for $name {
            type Params = Value;
            type Result = Value;
            const METHOD: &'static str = $method;
        }
    };
}
macro_rules! value_notification {
    ($name:ident, $method:expr) => {
        struct $name;
        impl Notification for $name {
            type Params = Value;
            const METHOD: &'static str = $method;
        }
    };
}

value_request!(Init, "initialize");
value_request!(Shutdown, "shutdown");
value_request!(DocumentSymbol, "textDocument/documentSymbol");
value_request!(WorkspaceSymbol, "workspace/symbol");
value_request!(Definition, "textDocument/definition");
value_request!(References, "textDocument/references");
value_request!(Hover, "textDocument/hover");

value_notification!(Initialized, "initialized");
value_notification!(DidOpen, "textDocument/didOpen");
value_notification!(DidChange, "textDocument/didChange");
value_notification!(DidClose, "textDocument/didClose");
value_notification!(Exit, "exit");
value_notification!(TsserverResponse, "tsserver/response");

/// Everything [`LspProcess::spawn`] needs to start one server process.
///
/// The initialize *parameters* are not part of this: [`LspProcess::initialize`]
/// builds them from the root and workspace folders it is given.
pub struct LspProcessConfig {
    /// Names the process in logs and errors — rediff's server config key,
    /// e.g. `rust-analyzer`.
    pub server_id: String,
    /// The executable to run.
    pub command: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// The working directory, when it differs from the inherited one.
    pub working_directory: Option<PathBuf>,
    /// Environment added on top of the inherited one — `ty`'s `VIRTUAL_ENV`
    /// and rust-analyzer's `CARGO_TARGET_DIR` ride here.
    pub environment: Vec<(String, String)>,
    /// The startup and request deadlines every call observes.
    pub timeouts: LspTimeouts,
}

/// A running language-server subprocess and the handle that drives it.
///
/// Owns the child, the stderr drain, and the async-lsp mainloop task. Dropping
/// it kills the child and reaps it, so no zombie is left even when no runtime
/// is around to drive tokio's orphan queue.
pub struct LspProcess {
    server_id: String,
    /// The child, with stdin/stdout/stderr already taken. Kept for `kill`,
    /// `wait`, and the drop-time reap; `None` once dropped.
    child: Option<Child>,
    /// async-lsp's handle to the server.
    socket: ServerSocket,
    timeouts: LspTimeouts,
    /// Version per open document: a `didChange` must carry a version greater
    /// than the `didOpen` that opened it, or a server may discard the change.
    doc_versions: Mutex<HashMap<String, i32>>,
    _mainloop: JoinHandle<()>,
    _stderr: JoinHandle<()>,
}

impl LspProcess {
    /// Spawn the server and wire the protocol, without initializing it.
    ///
    /// `notification_tx`, when given, receives *every* notification the server
    /// sends — the channel a Volar-based server's `tsserver/request` round-trip
    /// rides, answered through [`Self::notify_tsserver_response`].
    ///
    /// # Errors
    ///
    /// Returns [`RediffError::LSPError`] when the process cannot be spawned or
    /// its stdio cannot be taken.
    pub fn spawn(
        config: LspProcessConfig,
        notification_tx: Option<mpsc::UnboundedSender<AnyNotification>>,
    ) -> RediffResult<Self> {
        let LspProcessConfig {
            server_id,
            command,
            args,
            working_directory,
            environment,
            timeouts,
        } = config;

        let mut cmd = Command::new(&command);
        cmd.args(&args);
        if let Some(dir) = &working_directory {
            cmd.current_dir(dir);
        }
        for (key, value) in &environment {
            cmd.env(key, value);
        }
        // stderr is piped *because it is drained* — see the drain task below.
        // `kill_on_drop` is left off deliberately: `Drop` kills and reaps the
        // child itself, without a runtime, which tokio's orphan queue cannot
        // promise during unwind or shutdown.
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|err| {
            RediffError::LSPError(format!("cannot spawn '{server_id}' ({command}): {err}"))
        })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            RediffError::LSPError(format!("'{server_id}': spawned without stdin"))
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            RediffError::LSPError(format!("'{server_id}': spawned without stdout"))
        })?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| RediffError::LSPError(format!("'{server_id}': no stderr")))?;

        // The fix for the deadlock lsp-bridge ships: read stderr until the
        // server closes it, so a chatty server never fills the pipe buffer.
        let stderr_id = server_id.clone();
        let stderr_drain = tokio::spawn(async move {
            let drained = drain_stderr(tokio::io::BufReader::new(stderr), stderr_id).await;
            debug!(
                target: "rediff::lsp::stderr",
                drained, "stderr drain finished"
            );
        });

        let (socket, mainloop) =
            Self::start_client(server_id.clone(), notification_tx, stdout, stdin);

        Ok(Self {
            server_id,
            child: Some(child),
            socket,
            timeouts,
            doc_versions: Mutex::new(HashMap::new()),
            _mainloop: mainloop,
            _stderr: stderr_drain,
        })
    }

    /// Wire an async-lsp client mainloop over already-open IO and run it.
    ///
    /// Split out from [`Self::spawn`] so the protocol layer can be exercised
    /// over in-memory pipes in tests, with no child process involved.
    fn start_client(
        server_id: String,
        notification_tx: Option<mpsc::UnboundedSender<AnyNotification>>,
        input: impl tokio::io::AsyncRead + Unpin + Send + 'static,
        output: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
    ) -> (ServerSocket, JoinHandle<()>) {
        let (mainloop, socket) = MainLoop::new_client(move |_socket| {
            let mut router = Router::new(RouterState { notification_tx });
            // Tolerate every notification: forward it to the application (the
            // tsserver round-trip lives there) and keep the loop alive. The
            // default handler would *break* the loop on any unknown non-`$/`
            // method, which a real server routinely sends.
            router.unhandled_notification(|state, notification| {
                handle_notification(state, &notification);
                ControlFlow::Continue(())
            });
            // Answer every server request so none deadlocks: a correctly-sized
            // null array for `workspace/configuration`, `MethodNotFound` for
            // the rest.
            router.unhandled_request(|_, request| async move { answer_request(&request) });
            router
        });

        // The task holds a clone of the socket for its whole run. Dropping
        // the last socket closes async-lsp's event channel, and the loop
        // panics ("Sender is alive") when it finds the channel closed while
        // it is still running — and rediff's own handle, dropped whenever
        // the `LspProcess` is, is otherwise the channel's only sender. Held
        // here, the loop ends on the transport's EOF instead, which killing
        // the child in `Drop` guarantees.
        let socket_keepalive = socket.clone();

        let handle = tokio::spawn(async move {
            let _socket_keepalive = socket_keepalive;
            // tokio IO bridged to the futures-io traits `run_buffered` speaks;
            // the write side is `compat_write`, not `compat`.
            if let Err(err) = mainloop
                .run_buffered(input.compat(), output.compat_write())
                .await
            {
                // A clean shutdown EOFs the stream; anything else is worth a
                // debug line, not a panic — the process is already gone.
                debug!(
                    target: "rediff::lsp",
                    server = %server_id,
                    "mainloop ended: {err}"
                );
            }
        });

        (socket, handle)
    }

    /// Run the `initialize` handshake and return the server's advertised
    /// capabilities as raw JSON (the `capabilities` member of the result).
    ///
    /// Sends `initialize` (bounded by [`LspTimeouts::startup_timeout`]), then
    /// `initialized`. The caller deserializes the JSON into whatever
    /// lsp-types it speaks.
    ///
    /// # Errors
    ///
    /// [`RediffError::LSPError`] on timeout, transport failure, or a server
    /// error response.
    pub async fn initialize(
        &self,
        root: &Path,
        workspace_folders: &[PathBuf],
    ) -> RediffResult<Value> {
        let params = initialize_params(root, workspace_folders);

        let startup = self.timeouts.startup_timeout();
        let result = self
            .send_request::<Init>(startup, params)
            .await
            .map_err(|err| {
                RediffError::LSPError(format!(
                    "'{}' did not complete initialize within {}s: {err}",
                    self.server_id,
                    startup.as_secs_f64()
                ))
            })?;
        self.send_notification::<Initialized>(json!({}))?;
        debug!(target: "rediff::lsp", server = %self.server_id, "initialized");
        Ok(result.get("capabilities").cloned().unwrap_or(Value::Null))
    }

    /// `textDocument/documentSymbol` for `uri`, as the raw JSON answer — either
    /// a `DocumentSymbol[]` or a `SymbolInformation[]`, the caller's to tell
    /// apart. `null` becomes an empty array.
    ///
    /// # Errors
    ///
    /// [`RediffError::LSPError`] on timeout, transport failure, or a server
    /// error response.
    pub async fn document_symbol(&self, uri: &str) -> RediffResult<Value> {
        let answer = self
            .send_request::<DocumentSymbol>(
                self.timeouts.request_timeout(),
                json!({ "textDocument": { "uri": uri } }),
            )
            .await?;
        Ok(if answer.is_null() { json!([]) } else { answer })
    }

    /// `workspace/symbol` for `query`, as the raw JSON answer. The rust-analyzer
    /// readiness probe asks with it.
    ///
    /// # Errors
    ///
    /// As [`Self::document_symbol`].
    pub async fn workspace_symbol(&self, query: &str) -> RediffResult<Value> {
        self.send_request::<WorkspaceSymbol>(
            self.timeouts.request_timeout(),
            json!({ "query": query }),
        )
        .await
    }

    /// `textDocument/definition` at a position, as the raw JSON answer
    /// (a single location, an array, or links — or `null`).
    ///
    /// # Errors
    ///
    /// As [`Self::document_symbol`].
    pub async fn definition(&self, uri: &str, line: u32, character: u32) -> RediffResult<Value> {
        self.send_request::<Definition>(
            self.timeouts.request_timeout(),
            position_params(uri, line, character),
        )
        .await
    }

    /// `textDocument/references` at a position, as the raw JSON array of
    /// locations. `null` becomes an empty array.
    ///
    /// # Errors
    ///
    /// As [`Self::document_symbol`].
    pub async fn references(
        &self,
        uri: &str,
        line: u32,
        character: u32,
        include_declaration: bool,
    ) -> RediffResult<Value> {
        let answer = self
            .send_request::<References>(
                self.timeouts.request_timeout(),
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line, "character": character },
                    "context": { "includeDeclaration": include_declaration },
                }),
            )
            .await?;
        Ok(if answer.is_null() { json!([]) } else { answer })
    }

    /// `textDocument/hover` at a position, as the raw JSON answer (a `Hover`
    /// or `null`).
    ///
    /// # Errors
    ///
    /// As [`Self::document_symbol`].
    pub async fn hover(&self, uri: &str, line: u32, character: u32) -> RediffResult<Value> {
        self.send_request::<Hover>(
            self.timeouts.request_timeout(),
            position_params(uri, line, character),
        )
        .await
    }

    /// `textDocument/didOpen` for `uri`, opening it at version 1.
    ///
    /// # Errors
    ///
    /// [`RediffError::LSPError`] when the notification cannot be queued.
    pub fn did_open(&self, uri: &str, language_id: &str, text: &str) -> RediffResult<()> {
        if let Ok(mut versions) = self.doc_versions.lock() {
            versions.insert(uri.to_string(), 1);
        }
        self.send_notification::<DidOpen>(json!({
            "textDocument": {
                "uri": uri,
                "languageId": language_id,
                "version": 1,
                "text": text,
            }
        }))
    }

    /// `textDocument/didChange` replacing `uri`'s whole text, at a version
    /// bumped past the one [`Self::did_open`] (or an earlier change) set.
    ///
    /// # Errors
    ///
    /// [`RediffError::LSPError`] when the notification cannot be queued.
    pub fn did_change(&self, uri: &str, text: &str) -> RediffResult<()> {
        let version = {
            let mut versions = self
                .doc_versions
                .lock()
                .map_err(|_| RediffError::LSPError("document version lock poisoned".into()))?;
            let next = versions.get(uri).copied().unwrap_or(0) + 1;
            versions.insert(uri.to_string(), next);
            next
        };
        self.send_notification::<DidChange>(json!({
            "textDocument": { "uri": uri, "version": version },
            "contentChanges": [ { "text": text } ],
        }))
    }

    /// `textDocument/didClose` for `uri`, forgetting its version.
    ///
    /// # Errors
    ///
    /// [`RediffError::LSPError`] when the notification cannot be queued.
    pub fn did_close(&self, uri: &str) -> RediffResult<()> {
        if let Ok(mut versions) = self.doc_versions.lock() {
            versions.remove(uri);
        }
        self.send_notification::<DidClose>(json!({ "textDocument": { "uri": uri } }))
    }

    /// Answer a Volar-based server's `tsserver/request` round-trip with
    /// `reply` — the shape the request arrived in, mirrored back. A failing
    /// send only means the server is gone.
    ///
    /// # Errors
    ///
    /// [`RediffError::LSPError`] when the notification cannot be queued.
    pub fn notify_tsserver_response(&self, reply: Value) -> RediffResult<()> {
        self.send_notification::<TsserverResponse>(reply)
    }

    /// This process's name in logs and errors.
    #[must_use]
    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    /// Ask the server to shut down gracefully, then tell it to exit.
    ///
    /// Best effort: a server that ignores the handshake is killed on drop.
    ///
    /// # Errors
    ///
    /// [`RediffError::LSPError`] when the `exit` notification cannot be queued.
    pub async fn shutdown(&self) -> RediffResult<()> {
        // A server that never answers the request is not worth blocking on.
        let _ = timeout(
            self.timeouts.request_timeout(),
            self.socket.request::<Shutdown>(json!(null)),
        )
        .await;
        self.send_notification::<Exit>(json!(null))
    }

    /// Whether the child is still running.
    pub fn is_running(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|child| child.try_wait().ok().flatten().is_none())
    }

    /// Force-kill the child.
    ///
    /// # Errors
    ///
    /// [`RediffError::LSPError`] when the handle is gone or the kill fails.
    pub async fn kill(&mut self) -> RediffResult<()> {
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| missing_process(&self.server_id))?;
        child.kill().await.map_err(|err| {
            RediffError::LSPError(format!("cannot kill '{}': {err}", self.server_id))
        })
    }

    /// Wait for the child to exit, returning its status.
    ///
    /// # Errors
    ///
    /// [`RediffError::LSPError`] when the handle is gone or waiting fails.
    pub async fn wait(&mut self) -> RediffResult<std::process::ExitStatus> {
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| missing_process(&self.server_id))?;
        child.wait().await.map_err(|err| {
            RediffError::LSPError(format!("cannot wait on '{}': {err}", self.server_id))
        })
    }

    /// Send one JSON-parameterised request, bounded by `limit`, returning the
    /// raw JSON result.
    async fn send_request<W>(&self, limit: Duration, params: Value) -> RediffResult<Value>
    where
        W: Request<Params = Value, Result = Value>,
    {
        timeout(limit, self.socket.request::<W>(params))
            .await
            .map_err(|_| {
                RediffError::LSPError(format!(
                    "'{}' did not answer {} within {}s",
                    self.server_id,
                    W::METHOD,
                    limit.as_secs_f64()
                ))
            })?
            .map_err(|err| lsp_error(&self.server_id, &err))
    }

    /// Queue one JSON-parameterised notification.
    fn send_notification<N>(&self, params: Value) -> RediffResult<()>
    where
        N: Notification<Params = Value>,
    {
        self.socket
            .notify::<N>(params)
            .map_err(|err| lsp_error(&self.server_id, &err))
    }
}

impl Drop for LspProcess {
    fn drop(&mut self) {
        // Kill without waiting: `Drop` can run while unwinding or with no
        // runtime driving the scheduler, so awaiting the exit status here is
        // not safe. `start_kill` sends the signal synchronously.
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            // Hand the child to a detached thread that polls `try_wait` (a
            // synchronous call needing no runtime) so the exit status is
            // collected and the child cannot linger as a zombie. Already-reaped
            // children are skipped.
            if child.try_wait().ok().flatten().is_none() {
                let _ = std::thread::Builder::new()
                    .name("rediff-lsp-reaper".to_string())
                    .spawn(move || {
                        loop {
                            match child.try_wait() {
                                Ok(Some(_)) | Err(_) => break,
                                // SIGKILL cannot be caught, so this ends soon.
                                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                            }
                        }
                    });
            }
        }
    }
}

/// The router's state: where to forward every server notification.
struct RouterState {
    notification_tx: Option<mpsc::UnboundedSender<AnyNotification>>,
}

/// Forward one notification to the application, if a channel is set.
///
/// Every notification rides here — including the `tsserver/request` round-trips
/// a Volar-based server blocks on — so the client can answer what the protocol
/// layer cannot. Split out for testing.
fn handle_notification(state: &RouterState, notification: &AnyNotification) {
    debug!(
        target: "rediff::lsp",
        method = %notification.method,
        "server notification"
    );
    if let Some(tx) = &state.notification_tx {
        // A failing send only means the client stopped listening; nothing to do.
        let _ = tx.send(notification.clone());
    }
}

/// Build the answer to a request the server sent to the client.
///
/// `workspace/configuration` gets one `null` per requested item — some servers
/// (taplo included) panic when the answer's length does not match the request's.
/// Everything else gets `MethodNotFound`, which rediff cannot satisfy anyway: it
/// does not act on dynamic capability registration and has no UI to ask with.
/// Split out for testing.
fn answer_request(request: &AnyRequest) -> Result<Value, ResponseError> {
    match request.method.as_str() {
        "workspace/configuration" => {
            let items = request
                .params
                .get("items")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            Ok(Value::Array(vec![Value::Null; items]))
        }
        method => Err(ResponseError::new(
            ErrorCode::METHOD_NOT_FOUND,
            format!("client does not implement {method}"),
        )),
    }
}

/// Read stderr until EOF, logging each line, and return how many lines were
/// drained. This is the whole fix for the lsp-bridge deadlock: nothing reads
/// this pipe there, so a chatty server fills the ~64KB buffer and blocks.
async fn drain_stderr<R>(reader: R, server_id: String) -> usize
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let mut reader = reader;
    let mut drained = 0;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line).await {
            // EOF: the server closed stderr (it exited, or is going).
            Ok(0) => break,
            Ok(_) => {
                drained += 1;
                debug!(
                    target: "rediff::lsp::stderr",
                    server = %server_id,
                    "{}",
                    line.trim_end()
                );
            }
            Err(err) => {
                warn!(
                    target: "rediff::lsp::stderr",
                    server = %server_id,
                    "stderr drain stopped: {err}"
                );
                break;
            }
        }
    }
    drained
}

/// The `initialize` request's params: the root and the workspace folders
/// it is also listed under, rediff's identity, and the client
/// capabilities — nothing but the hover's content formats. Split out for
/// testing.
fn initialize_params(root: &Path, workspace_folders: &[PathBuf]) -> Value {
    let folders: Vec<Value> = workspace_folders
        .iter()
        .map(|folder| {
            json!({
                "uri": uri_for_path(folder),
                "name": folder
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("workspace"),
            })
        })
        .collect();
    json!({
        "processId": std::process::id(),
        "clientInfo": { "name": "rediff", "version": env!("CARGO_PKG_VERSION") },
        // Rediff asks plain questions and reads plain answers; it acts
        // on no dynamic registration, progress, or edit application.
        // The one capability it names is the hover's content formats:
        // the card renders markdown through the app's text view, and
        // servers that can answer hover richer than plaintext — `ty`
        // dumps raw signatures behind dashed rules otherwise — answer
        // what the card reads whole once the client names it.
        // Markdown first: the card reads it in full.
        "capabilities": {
            "textDocument": {
                "hover": {
                    "contentFormat": ["markdown", "plaintext"],
                },
            },
        },
        "trace": "off",
        "workspaceFolders": folders,
        "rootPath": root.to_string_lossy(),
        "rootUri": uri_for_path(root),
    })
}

/// A `textDocumentPosition` params object: the document plus a position.
fn position_params(uri: &str, line: u32, character: u32) -> Value {
    json!({
        "textDocument": { "uri": uri },
        "position": { "line": line, "character": character },
    })
}

/// A `file://` URI for `path`, each segment percent-encoded — the same
/// encoding [`crate::lsp::client`]'s document URIs use, so the root and folder
/// URIs in `initialize` match the documents rediff later opens.
fn uri_for_path(path: &Path) -> String {
    let encoded = path
        .to_string_lossy()
        .split('/')
        .map(urlencoding::encode)
        .collect::<Vec<_>>()
        .join("/");
    format!("file://{encoded}")
}

/// Map an async-lsp failure onto rediff's error type, naming the server.
///
/// A `ContentModified` (-32801) answer — the server's way of saying a
/// document it was just told about is still settling — becomes
/// [`RediffError::LSPContentModified`] so the client's settling loop can
/// recognize and retry it; everything else is a plain [`RediffError::LSPError`].
fn lsp_error(server_id: &str, err: &async_lsp::Error) -> RediffError {
    if let async_lsp::Error::Response(response) = err
        && response.code == ErrorCode::CONTENT_MODIFIED
    {
        return RediffError::LSPContentModified(format!("'{server_id}': {}", response.message));
    }
    RediffError::LSPError(format!("'{server_id}': {err}"))
}

fn missing_process(server_id: &str) -> RediffError {
    RediffError::LSPError(format!("'{server_id}': process handle is gone"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // `AnyRequest`/`AnyNotification` are `#[non_exhaustive]`, so they are
    // built by deserializing the wire shape rather than by struct literal.
    fn request(method: &str, params: &Value) -> AnyRequest {
        serde_json::from_value(json!({
            "id": 1,
            "method": method,
            "params": params,
        }))
        .expect("a well-formed request deserializes")
    }

    fn notification(method: &str, params: &Value) -> AnyNotification {
        serde_json::from_value(json!({
            "method": method,
            "params": params,
        }))
        .expect("a well-formed notification deserializes")
    }

    #[test]
    fn workspace_configuration_is_answered_with_one_null_per_item() {
        // Two items requested — the answer must carry exactly two values or
        // servers like taplo panic on the mismatch.
        let req = request(
            "workspace/configuration",
            &json!({ "items": [{ "section": "taplo" }, {}] }),
        );
        match answer_request(&req) {
            Ok(Value::Array(values)) => {
                assert_eq!(values, vec![Value::Null, Value::Null]);
            }
            other => panic!("expected a null array, got {other:?}"),
        }
    }

    #[test]
    fn workspace_configuration_without_items_is_an_empty_array() {
        let req = request("workspace/configuration", &json!({}));
        assert_eq!(answer_request(&req).unwrap(), Value::Array(vec![]));
    }

    #[test]
    fn unknown_requests_are_method_not_found() {
        let req = request("client/registerCapability", &json!({}));
        let err = answer_request(&req).expect_err("must not be answered with a result");
        assert_eq!(err.code, ErrorCode::METHOD_NOT_FOUND);
        assert!(err.message.contains("registerCapability"), "{err}");
    }

    #[test]
    fn initialize_params_advertise_the_root_and_its_folders() {
        let root = Path::new("/repo");
        let params = initialize_params(
            root,
            &[PathBuf::from("/repo"), PathBuf::from("/repo/apps/api")],
        );

        // The root anchors the session...
        assert_eq!(params["rootPath"], json!("/repo"));
        assert_eq!(params["rootUri"], json!("file:///repo"));
        // ...and is also listed as a workspace folder: some servers only
        // prepare their per-workspace settings for folders listed here.
        assert_eq!(params["workspaceFolders"][0]["uri"], json!("file:///repo"));
        assert_eq!(params["workspaceFolders"][0]["name"], json!("repo"));
        assert_eq!(
            params["workspaceFolders"][1]["uri"],
            json!("file:///repo/apps/api")
        );
        // Rediff names the one capability it needs — the hover's
        // content formats, markdown first — and advertises nothing else.
        assert_eq!(
            params["capabilities"],
            json!({
                "textDocument": {
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                },
            })
        );
        assert_eq!(params["trace"], json!("off"));
    }

    #[test]
    fn lsp_error_keeps_content_modified_recognizable() {
        // The settling answer: -32801 becomes its own variant so the
        // client's retry loop can match it.
        let err = lsp_error(
            "rust-analyzer",
            &async_lsp::Error::Response(ResponseError::new(
                ErrorCode::CONTENT_MODIFIED,
                "content modified",
            )),
        );
        assert!(
            matches!(err, RediffError::LSPContentModified(_)),
            "got {err}"
        );
        assert!(err.to_string().contains("rust-analyzer"), "{err}");

        // Anything else stays a plain LSP error.
        let err = lsp_error(
            "gopls",
            &async_lsp::Error::Response(ResponseError::new(ErrorCode::INTERNAL_ERROR, "boom")),
        );
        assert!(matches!(err, RediffError::LSPError(_)), "got {err}");
        assert!(err.to_string().contains("gopls"), "{err}");
    }

    #[test]
    fn notifications_are_forwarded_to_the_channel() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let state = RouterState {
            notification_tx: Some(tx),
        };
        let notification = notification("tsserver/request", &json!([[1, "_vue:projectInfo", {}]]));
        handle_notification(&state, &notification);
        let forwarded = rx.try_recv().expect("the notification was forwarded");
        assert_eq!(forwarded.method, "tsserver/request");
    }

    #[test]
    fn notifications_are_tolerated_without_a_channel() {
        // No channel: the handler must still succeed (and not panic) so the
        // mainloop keeps running.
        let state = RouterState {
            notification_tx: None,
        };
        let notification = notification("window/logMessage", &json!({}));
        handle_notification(&state, &notification);
    }

    #[tokio::test]
    async fn stderr_drain_consumes_every_line() {
        // A reader with far more than a pipe buffer's worth of data: the drain
        // must read it all to EOF rather than blocking or dropping it.
        let (mut writer, reader) = tokio::io::duplex(1024 * 1024);
        let writer_task = tokio::spawn(async move {
            for i in 0..5_000u32 {
                use tokio::io::AsyncWriteExt;
                let _ = writer
                    .write_all(format!("line {i}: {}\n", "x".repeat(40)).as_bytes())
                    .await;
            }
        });
        let drained = drain_stderr(tokio::io::BufReader::new(reader), "test".to_string()).await;
        writer_task.await.unwrap();
        assert_eq!(drained, 5_000, "every line must be drained");
    }

    /// The regression lsp-bridge ships: a server that writes more than a pipe
    /// buffer's worth to stderr must not block. Nothing here speaks LSP — the
    /// point is purely that the drain keeps the child from filling the ~64KB
    /// pipe and hanging. Were stderr left unread (as lsp-bridge leaves it),
    /// this process would stall mid-flood and `wait` would time out.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stderr_flood_does_not_deadlock_the_process() {
        let config = LspProcessConfig {
            server_id: "flood".to_string(),
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                // ~3000 lines of 80 bytes: far past a 64KB pipe buffer.
                "i=0; while [ $i -lt 3000 ]; do printf '%s\\n' 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' >&2; i=$((i+1)); done"
                    .to_string(),
            ],
            working_directory: None,
            environment: Vec::new(),
            timeouts: LspTimeouts::default(),
        };
        let mut process = LspProcess::spawn(config, None).expect("spawn");
        let status = timeout(Duration::from_secs(30), process.wait())
            .await
            .expect("a drained stderr never deadlocks the process — this timed out")
            .expect("wait succeeds");
        assert!(status.success(), "the flooding process exited cleanly");
    }

    /// Dropping must kill the child and reap it so no zombie lingers, even
    /// though `Drop` cannot await a runtime. Mirrors lsp-bridge's reaper test.
    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_kills_and_reaps_the_child() {
        let config = LspProcessConfig {
            server_id: "sleeper".to_string(),
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "sleep 30".to_string()],
            working_directory: None,
            environment: Vec::new(),
            timeouts: LspTimeouts::default(),
        };
        let process = LspProcess::spawn(config, None).expect("spawn");
        let pid = process
            .child
            .as_ref()
            .and_then(Child::id)
            .expect("the spawned child has a pid");

        drop(process);

        // On Linux the process table is directly observable: the child must
        // leave it entirely — killed and reaped, not lingering as a zombie.
        #[cfg(target_os = "linux")]
        {
            let start = std::time::Instant::now();
            loop {
                if std::fs::metadata(format!("/proc/{pid}")).is_err() {
                    break;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "the child (pid {pid}) was not reaped — still in /proc"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// The mainloop task must survive its socket being dropped. Closing
    /// async-lsp's event channel underneath the running loop panics it
    /// ("Sender is alive"), and dropping the `LspProcess` drops exactly
    /// that socket — while the server it talks to may still be alive.
    #[tokio::test]
    async fn dropping_the_socket_does_not_panic_the_mainloop() {
        let (input, output) = tokio::io::duplex(1024);
        let (socket, handle) = LspProcess::start_client("test".to_string(), None, input, output);

        drop(socket);
        // A channel closing underneath the loop panics it within moments of
        // being woken; a loop whose channel stays open stays parked.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !handle.is_finished(),
            "the mainloop task must not end when its socket is dropped"
        );
    }

    /// Dropping a running process must leave its mainloop task to end on
    /// its own — the kill EOFs the transport, the loop exits on that EOF —
    /// instead of panicking on the socket dropping underneath it. The
    /// handle is swapped out so the drop that owns it cannot take it away.
    #[cfg(unix)]
    #[expect(clippy::used_underscore_binding)]
    #[tokio::test]
    async fn dropping_a_running_process_ends_its_mainloop_cleanly() {
        let config = LspProcessConfig {
            server_id: "doomed".to_string(),
            // `sleep` directly, not through a shell: under dash (CI's
            // `/bin/sh`) `sh -c 'sleep 30'` forks, and SIGKILLing the shell
            // leaves the `sleep` grandchild holding the stdout pipe — no EOF,
            // so the mainloop never ends. The direct child must itself be the
            // process whose death closes the pipes.
            command: "/bin/sleep".to_string(),
            args: vec!["30".to_string()],
            working_directory: None,
            environment: Vec::new(),
            timeouts: LspTimeouts::default(),
        };
        let mut process = LspProcess::spawn(config, None).expect("spawn");

        let placeholder = tokio::spawn(async {});
        let mainloop = std::mem::replace(&mut process._mainloop, placeholder);

        drop(process);

        // The killed child EOFs the transport; the loop must exit on that,
        // not panic on the channel closing with it.
        let outcome = timeout(Duration::from_secs(10), mainloop)
            .await
            .expect("the mainloop task ends once the child is dead");
        assert!(
            outcome.is_ok(),
            "the mainloop task must end cleanly, not with a panic: {outcome:?}"
        );
    }
}
