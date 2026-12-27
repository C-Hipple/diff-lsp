//! Communication with a backend language server (rust-analyzer, gopls, ...).
//!
//! Each backend gets:
//! * one writer (behind an async mutex) for its stdin, so messages are never interleaved,
//! * one dedicated reader task owning a single persistent buffered reader of its stdout,
//!   which dispatches responses to waiting callers by request id, answers
//!   server->client requests, and logs (or forwards) notifications,
//! * one task draining stderr into the log so a chatty backend can't fill the pipe.
//!
//! Requests are async, time out after [`REQUEST_TIMEOUT`], and can run concurrently.

use anyhow::{anyhow, Result};
use expanduser::expanduser;
use log::{debug, info, warn};
use std::collections::{BTreeMap, HashMap};
use std::fs::canonicalize;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::BufReader;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tower_lsp::lsp_types::request::{
    GotoImplementationParams, GotoImplementationResponse, GotoTypeDefinitionParams,
    GotoTypeDefinitionResponse,
};
use tower_lsp::lsp_types::*;

use crate::backend_config::{configuration_result, split_args};
use crate::backend_events::EditorSupport;
use crate::documents::{read_source, DocumentEvent, OpenDocuments};
use crate::SupportedFileType;

const HEADER_CONTENT_LENGTH: &str = "content-length";
const HEADER_CONTENT_TYPE: &str = "content-type";

/// How long to wait for a backend to answer an ordinary request.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// `initialize` can be slow for large projects / heavyweight servers.
pub const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a backend gets to answer `shutdown`, and then to exit, before it's killed.
const SHUTDOWN_STEP_TIMEOUT: Duration = Duration::from_secs(1);

/// LSP's `ContentModified`: the backend's state changed while it computed the
/// answer, e.g. because it is still loading the project.
const CONTENT_MODIFIED: i64 = -32801;
/// Waits before each retry of a request that failed with [`CONTENT_MODIFIED`].
const RETRY_DELAYS: [Duration; 5] = [
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
    Duration::from_millis(800),
    Duration::from_millis(1600),
];

/// An error response from a backend. Returned inside `anyhow::Error`; use
/// `downcast_ref` to get at the code.
#[derive(Debug, Clone)]
pub struct ResponseError {
    pub backend: String,
    pub method: String,
    pub code: i64,
    /// The JSON-RPC error object.
    pub error: Value,
}

impl std::fmt::Display for ResponseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{}] {} failed: {}",
            self.backend, self.method, self.error
        )
    }
}

impl std::error::Error for ResponseError {}

type BoxedWriter = Box<dyn AsyncWrite + Send + Unpin>;
type PendingMap = HashMap<i64, oneshot::Sender<Value>>;

/// State shared between callers and the reader task.
struct Shared {
    name: String,
    writer: Mutex<BoxedWriter>,
    pending: StdMutex<PendingMap>,
    next_id: AtomicI64,
    notification_tx: StdMutex<Option<mpsc::UnboundedSender<Value>>>,
    /// What `workspace/configuration` requests are answered from.
    settings: OnceLock<Value>,
    /// True once the connection is gone. Only set while holding `pending`.
    exited: watch::Sender<bool>,
}

impl Shared {
    async fn write_value(&self, value: &Value) -> Result<()> {
        let body = serde_json::to_string(value)?;
        let msg = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        let mut writer = self.writer.lock().await;
        let written = async {
            writer.write_all(msg.as_bytes()).await?;
            writer.flush().await
        }
        .await;
        if written.is_err() {
            self.mark_exited();
        }
        Ok(written?)
    }

    fn take_pending(&self, id: i64) -> Option<oneshot::Sender<Value>> {
        self.pending.lock().unwrap().remove(&id)
    }

    /// Handle one message read from the backend.
    async fn dispatch(&self, msg: Value) {
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_string);
        let id = msg.get("id").cloned().filter(|v| !v.is_null());

        match (method, id) {
            // Response to one of our requests.
            (None, Some(id)) => {
                let sender = id.as_i64().and_then(|n| self.take_pending(n));
                match sender {
                    Some(tx) => {
                        let _ = tx.send(msg);
                    }
                    None => debug!(
                        "[{}] response for unknown/expired request id {}",
                        self.name, id
                    ),
                }
            }
            // Server -> client request; must be answered or some servers stall.
            (Some(method), Some(id)) => {
                let reply =
                    reply_to_server_request(&method, msg.get("params"), id, self.settings.get());
                debug!("[{}] answering server request {}", self.name, method);
                if let Err(e) = self.write_value(&reply).await {
                    warn!("[{}] failed to answer {}: {}", self.name, method, e);
                }
            }
            // Notification.
            (Some(method), None) => {
                debug!("[{}] notification {}: {}", self.name, method, msg);
                let tx = self.notification_tx.lock().unwrap().clone();
                if let Some(tx) = tx {
                    let _ = tx.send(msg);
                }
            }
            (None, None) => debug!("[{}] ignoring malformed message: {}", self.name, msg),
        }
    }

    /// Fail every outstanding request (dropping the senders wakes the waiters)
    /// and refuse new ones.
    fn mark_exited(&self) {
        let mut pending = self.pending.lock().unwrap();
        pending.clear();
        self.exited.send_replace(true);
    }
}

/// Build the response to a request the backend sent to us.
pub fn reply_to_server_request(
    method: &str,
    params: Option<&Value>,
    id: Value,
    settings: Option<&Value>,
) -> Value {
    match method {
        "workspace/configuration" => {
            json!({"jsonrpc": "2.0", "id": id, "result": configuration_result(settings, params)})
        }
        // Everything else (workDoneProgress/create, register/unregisterCapability,
        // showMessageRequest, the */refresh requests, ...) gets a null result:
        // the server only needs an answer so it isn't left waiting, and an
        // error would make some servers log or retry.
        _ => json!({"jsonrpc": "2.0", "id": id, "result": null}),
    }
}

async fn reader_loop<R: AsyncBufRead + Unpin>(shared: Arc<Shared>, mut reader: R) {
    loop {
        match read_message(&mut reader).await {
            Ok(Some(body)) => match serde_json::from_str::<Value>(&body) {
                Ok(v) => shared.dispatch(v).await,
                Err(e) => warn!(
                    "[{}] invalid JSON from backend: {} ({})",
                    shared.name, e, body
                ),
            },
            Ok(None) => {
                info!("[{}] backend closed stdout", shared.name);
                break;
            }
            Err(e) => {
                warn!("[{}] error reading from backend: {}", shared.name, e);
                break;
            }
        }
    }
    shared.mark_exited();
    // Closing the channel tells the receiver that this backend is gone.
    shared.notification_tx.lock().unwrap().take();
}

pub struct ClientForBackendServer {
    pub lsp_command: String,
    path: Option<PathBuf>,
    process_id: Option<u32>,
    initialization_options: Option<Value>,
    shared: Arc<Shared>,
    started: Instant,
    /// The source files open in this process.
    documents: Mutex<OpenDocuments>,
    // Held so the child is killed when the client is dropped.
    child: Mutex<Option<Child>>,
}

impl std::fmt::Debug for ClientForBackendServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientForBackendServer")
            .field("lsp_command", &self.lsp_command)
            .field("path", &self.path)
            .field("process_id", &self.process_id)
            .finish()
    }
}

/// Errors read as a [`crate::server::BackendFailure`] reason ("<command> not found").
fn start_server(command: &str, args: &[String], root: &Path) -> Result<Child> {
    let mut process = Command::new(expanduser(command).unwrap_or_else(|_| PathBuf::from(command)));
    process.args(args);
    process
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => anyhow!("not found"),
            _ => anyhow!("could not be started: {}", e),
        })
}

fn root_dir(dir: &str) -> Result<PathBuf> {
    let path = expanduser(dir)
        .and_then(canonicalize)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                anyhow!("not started: root folder {} does not exist", dir)
            }
            _ => anyhow!("not started: can't use root folder {}: {}", dir, e),
        })?;
    if !path.is_dir() {
        return Err(anyhow!("not started: root {} is not a folder", dir));
    }
    Ok(path)
}

impl ClientForBackendServer {
    /// [`spawn`](Self::spawn) with the arguments in one whitespace-separated string.
    pub fn new(command: String, args: Option<String>, directory: &str) -> Result<Self> {
        Self::spawn(command, &split_args(args), directory)
    }

    /// Spawn the backend process and start its reader/stderr tasks.
    /// Must be called from within a tokio runtime.
    pub fn spawn(command: String, args: &[String], directory: &str) -> Result<Self> {
        let root = root_dir(directory)?;
        let mut child = start_server(&command, args, &root)?;
        let stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        if let Some(stderr) = child.stderr.take() {
            let name = command.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    debug!("[{} stderr] {}", name, line);
                }
            });
        }
        let mut client = Self::from_streams(command, stdout, stdin);
        client.process_id = child.id();
        client.path = Some(root);
        client.child = Mutex::new(Some(child));
        Ok(client)
    }

    /// Build a client over arbitrary streams (used by `new`, and by tests).
    pub fn from_streams<R, W>(name: String, reader: R, writer: W) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let shared = Arc::new(Shared {
            name: name.clone(),
            writer: Mutex::new(Box::new(writer)),
            pending: StdMutex::new(HashMap::new()),
            next_id: AtomicI64::new(1),
            notification_tx: StdMutex::new(None),
            settings: OnceLock::new(),
            exited: watch::Sender::new(false),
        });
        tokio::spawn(reader_loop(shared.clone(), BufReader::new(reader)));
        ClientForBackendServer {
            lsp_command: name,
            path: None,
            process_id: None,
            initialization_options: None,
            shared,
            started: Instant::now(),
            child: Mutex::new(None),
            documents: Mutex::new(OpenDocuments::default()),
        }
    }

    /// Sets the `initializationOptions` and settings for this backend.  Call it
    /// before `initialize`.
    pub fn with_configuration(
        mut self,
        initialization_options: Option<Value>,
        settings: Option<Value>,
    ) -> Self {
        self.initialization_options = initialization_options;
        if let Some(settings) = settings {
            let _ = self.shared.settings.set(settings);
        }
        self
    }

    /// Hook point: every notification from the backend (e.g. publishDiagnostics)
    /// is forwarded to `tx` as raw JSON.
    pub fn set_notification_handler(&self, tx: mpsc::UnboundedSender<Value>) {
        *self.shared.notification_tx.lock().unwrap() = Some(tx);
    }

    /// Number of requests still waiting on a response.
    pub fn pending_requests(&self) -> usize {
        self.shared.pending.lock().unwrap().len()
    }

    /// True once the backend closed its output or no longer reads its input.
    pub fn has_exited(&self) -> bool {
        *self.shared.exited.borrow()
    }

    /// Becomes true when the backend exits. Doesn't keep the backend alive.
    pub fn exit_watch(&self) -> watch::Receiver<bool> {
        self.shared.exited.subscribe()
    }

    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    /// Sends `shutdown` and `exit`, and kills the process if it doesn't
    /// comply in time.
    pub async fn shutdown(&self) {
        let _ = tokio::time::timeout(SHUTDOWN_STEP_TIMEOUT, self.request("shutdown", Value::Null))
            .await;
        let mut child = self.child.lock().await.take();
        let stopped = tokio::time::timeout(SHUTDOWN_STEP_TIMEOUT, async {
            let _ = self.notify("exit", Value::Null).await;
            if let Some(child) = child.as_mut() {
                let _ = child.wait().await;
            }
        })
        .await;
        match (stopped, child) {
            (Err(_), Some(mut child)) => {
                warn!("[{}] did not exit in time, killing it", self.lsp_command);
                let _ = child.kill().await;
            }
            _ => info!("[{}] stopped", self.lsp_command),
        }
    }

    pub async fn initialize(&self) -> Result<InitializeResult> {
        self.initialize_for(&EditorSupport::default()).await
    }

    /// `initialize`, declaring only what the editor can handle.
    #[allow(deprecated)] // root_path is deprecated but some servers still want it
    pub async fn initialize_for(&self, editor: &EditorSupport) -> Result<InitializeResult> {
        debug!("initialize path: {:?}", self.path);
        let root_path = self
            .path
            .as_ref()
            .and_then(|p| p.clone().into_os_string().into_string().ok());
        let root_uri = self.path.as_ref().and_then(|p| Url::from_file_path(p).ok());
        let workspace_folders = match (&root_uri, &self.path) {
            (Some(uri), Some(path)) => Some(vec![WorkspaceFolder {
                uri: uri.clone(),
                name: path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned()),
            }]),
            _ => None,
        };
        let params = InitializeParams {
            process_id: Some(std::process::id()),
            root_path,
            root_uri,
            initialization_options: self.initialization_options.clone(),
            capabilities: ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    symbol: Some(WorkspaceSymbolClientCapabilities::default()),
                    // Only offered when there's something to answer with.
                    configuration: self.shared.settings.get().map(|_| true),
                    did_change_configuration: self
                        .shared
                        .settings
                        .get()
                        .map(|_| Default::default()),
                    ..Default::default()
                }),
                text_document: Some(TextDocumentClientCapabilities {
                    hover: Some(editor.hover_capabilities()),
                    references: None,
                    implementation: Some(GotoCapability::default()),
                    call_hierarchy: Some(CallHierarchyClientCapabilities::default()),
                    document_symbol: Some(DocumentSymbolClientCapabilities {
                        hierarchical_document_symbol_support: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                window: editor.window_capabilities(),
                general: None,
                experimental: None,
            },
            trace: None,
            workspace_folders,
            client_info: Some(ClientInfo {
                name: "diff-lsp-client".to_string(),
                version: Some("0.0.1".to_string()),
            }),
            locale: None,
        };
        let raw = self
            .request_with_timeout("initialize", params, INITIALIZE_TIMEOUT)
            .await?;
        Ok(serde_json::from_value(raw)?)
    }

    pub async fn initialized(&self) {
        if let Err(e) = self.notify("initialized", InitializedParams {}).await {
            warn!("[{}] failed to send initialized: {}", self.lsp_command, e);
        }
        // Some servers (pylsp, typescript-language-server) only take settings
        // from this; others ask for them with workspace/configuration.
        if let Some(settings) = self.shared.settings.get() {
            let params = json!({ "settings": settings });
            if let Err(e) = self
                .notify("workspace/didChangeConfiguration", params)
                .await
            {
                warn!("[{}] failed to send settings: {}", self.lsp_command, e);
            }
        }
    }

    /// Send a request and wait (up to [`REQUEST_TIMEOUT`]) for its result.
    /// Retries a few times while the backend answers `ContentModified`.
    pub async fn request<P: Serialize>(&self, method: &str, params: P) -> Result<Value> {
        let params = serde_json::to_value(params)?;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        for delay in RETRY_DELAYS {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.request_with_timeout(method, &params, remaining).await {
                Err(e) if is_content_modified(&e) => {
                    info!("{}; retrying in {:?}", e, delay);
                    tokio::time::sleep(delay).await;
                }
                res => return res,
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.request_with_timeout(method, &params, remaining).await
    }

    pub async fn request_with_timeout<P: Serialize>(
        &self,
        method: &str,
        params: P,
        timeout: Duration,
    ) -> Result<Value> {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let mut msg = message(method, params)?;
        msg["id"] = json!(id);
        {
            let mut pending = self.shared.pending.lock().unwrap();
            if self.has_exited() {
                return Err(anyhow!("[{}] backend exited", self.lsp_command));
            }
            pending.insert(id, tx);
        }
        if let Err(e) = self.shared.write_value(&msg).await {
            self.shared.take_pending(id);
            return Err(e);
        }

        let resp = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(_)) => return Err(anyhow!("[{}] backend exited", self.lsp_command)),
            Err(_) => {
                self.shared.take_pending(id);
                let _ = self.notify("$/cancelRequest", json!({ "id": id })).await;
                return Err(anyhow!(
                    "[{}] request {} timed out after {:?}",
                    self.lsp_command,
                    method,
                    timeout
                ));
            }
        };

        if let Some(err) = resp.get("error") {
            return Err(ResponseError {
                backend: self.lsp_command.clone(),
                method: method.to_string(),
                code: err.get("code").and_then(Value::as_i64).unwrap_or(0),
                error: err.clone(),
            }
            .into());
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Send a notification (no response expected).
    pub async fn notify<P: Serialize>(&self, method: &str, params: P) -> Result<()> {
        debug!(
            "Sending notification {} to backend {}",
            method, self.lsp_command
        );
        self.shared.write_value(&message(method, params)?).await
    }

    async fn notify_document_event(&self, event: &DocumentEvent) -> Result<()> {
        match event {
            DocumentEvent::Open(p) => self.notify("textDocument/didOpen", p).await,
            DocumentEvent::Change(p) => self.notify("textDocument/didChange", p).await,
            DocumentEvent::Save(p) => self.notify("textDocument/didSave", p).await,
            DocumentEvent::Close(p) => self.notify("textDocument/didClose", p).await,
        }
    }

    /// Opens, updates and closes source files in the backend so that it has
    /// exactly the `wanted` ones open, with their current text on disk.
    ///
    /// Concurrent calls run one at a time, and `wanted` is only evaluated when
    /// its turn comes, so the last one always acts on the latest state.
    pub async fn sync_documents(
        &self,
        file_type: SupportedFileType,
        wanted: impl Future<Output = Vec<Url>>,
    ) {
        let mut documents = self.documents.lock().await;
        let events = documents.reconcile(file_type, &wanted.await, read_source);
        if let Err(e) = self.notify_document_events(events).await {
            warn!("[{}] failed to update open files: {}", self.lsp_command, e);
        }
    }

    /// Like [`Self::sync_documents`], with `texts` as the open files instead of
    /// what's on disk.  Nothing was saved, so no `didSave` is sent.
    pub async fn sync_texts(
        &self,
        file_type: SupportedFileType,
        texts: &BTreeMap<Url, String>,
    ) -> Result<()> {
        let mut documents = self.documents.lock().await;
        let wanted: Vec<Url> = texts.keys().cloned().collect();
        let mut events = documents.reconcile(file_type, &wanted, |uri| texts.get(uri).cloned());
        events.retain(|event| !matches!(event, DocumentEvent::Save(_)));
        self.notify_document_events(events).await
    }

    async fn notify_document_events(&self, events: Vec<DocumentEvent>) -> Result<()> {
        for event in &events {
            self.notify_document_event(event).await?;
        }
        Ok(())
    }

    /// Request + deserialize; a null or unparseable result becomes `Ok(None)`.
    async fn typed_request<P: Serialize, T: DeserializeOwned>(
        &self,
        method: &str,
        params: P,
    ) -> Result<Option<T>> {
        let raw = self.request(method, params).await?;
        match serde_json::from_value::<Option<T>>(raw) {
            Ok(v) => Ok(v),
            Err(e) => {
                info!(
                    "[{}] could not parse {} result: {}",
                    self.lsp_command, method, e
                );
                Ok(None)
            }
        }
    }

    pub async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        debug!("Doing hover with the params: {:?}", params);
        self.typed_request("textDocument/hover", params).await
    }

    pub async fn goto_definition(
        &self,
        params: &GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        debug!("Doing goto definition with the params: {:?}", params);
        self.typed_request("textDocument/definition", params).await
    }

    pub async fn goto_type_definition(
        &self,
        params: &GotoTypeDefinitionParams,
    ) -> Result<Option<GotoTypeDefinitionResponse>> {
        debug!("Doing goto type definition with the params: {:?}", params);
        self.typed_request("textDocument/typeDefinition", params)
            .await
    }

    pub async fn references(&self, params: &ReferenceParams) -> Result<Option<Vec<Location>>> {
        debug!("Doing references with the params: {:?}", params);
        self.typed_request("textDocument/references", params).await
    }

    pub async fn document_symbol(
        &self,
        params: &DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        debug!("Doing document symbol with the params: {:?}", params);
        self.typed_request("textDocument/documentSymbol", params)
            .await
    }

    pub async fn goto_implementation(
        &self,
        params: &GotoImplementationParams,
    ) -> Result<Option<GotoImplementationResponse>> {
        debug!("Doing goto implementation with the params: {:?}", params);
        self.typed_request("textDocument/implementation", params)
            .await
    }

    pub async fn prepare_call_hierarchy(
        &self,
        params: &CallHierarchyPrepareParams,
    ) -> Result<Option<Vec<CallHierarchyItem>>> {
        debug!("Doing prepare call hierarchy with the params: {:?}", params);
        self.typed_request("textDocument/prepareCallHierarchy", params)
            .await
    }

    pub async fn incoming_calls(
        &self,
        params: &CallHierarchyIncomingCallsParams,
    ) -> Result<Option<Vec<CallHierarchyIncomingCall>>> {
        debug!("Doing incoming calls with the params: {:?}", params);
        self.typed_request("callHierarchy/incomingCalls", params)
            .await
    }

    pub async fn outgoing_calls(
        &self,
        params: &CallHierarchyOutgoingCallsParams,
    ) -> Result<Option<Vec<CallHierarchyOutgoingCall>>> {
        debug!("Doing outgoing calls with the params: {:?}", params);
        self.typed_request("callHierarchy/outgoingCalls", params)
            .await
    }

    pub async fn workspace_symbol(
        &self,
        params: &WorkspaceSymbolParams,
    ) -> Result<Option<Vec<SymbolInformation>>> {
        debug!("Doing workspace symbol with the params: {:?}", params);
        self.typed_request("workspace/symbol", params).await
    }

    /// Messages are now read continuously by the reader task; this just reports state.
    pub fn check_messages(&self) {
        info!(
            "[{}] {} pending request(s)",
            self.lsp_command,
            self.pending_requests()
        );
    }
}

/// A JSON-RPC message without an id. Null `params` are left out, as the spec
/// requires for methods that take none.
fn message<P: Serialize>(method: &str, params: P) -> Result<Value> {
    let mut msg = json!({ "jsonrpc": "2.0", "method": method });
    let params = serde_json::to_value(params)?;
    if !params.is_null() {
        msg["params"] = params;
    }
    Ok(msg)
}

fn is_content_modified(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ResponseError>()
        .is_some_and(|e| e.code == CONTENT_MODIFIED)
}

pub enum LspHeader {
    ContentType,
    ContentLength(usize),
}

pub fn parse_header(s: &str) -> Result<LspHeader> {
    let (name, value) = s
        .split_once(':')
        .ok_or_else(|| anyhow!("Malformed header: {:?}", s))?;
    let name = name.trim().to_lowercase();
    let value = value.trim();
    match name.as_str() {
        HEADER_CONTENT_TYPE => Ok(LspHeader::ContentType),
        HEADER_CONTENT_LENGTH => Ok(LspHeader::ContentLength(value.parse::<usize>()?)),
        other => Err(anyhow!("Unknown header: {:?}", other)),
    }
}

/// Read one LSP message body. Returns `Ok(None)` on a clean EOF before any header.
pub async fn read_message<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<String>> {
    let mut line = String::new();
    let mut content_length: Option<usize> = None;
    let mut saw_header = false;

    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            if saw_header {
                return Err(anyhow!("EOF in the middle of LSP headers"));
            }
            return Ok(None);
        }
        if line.trim().is_empty() {
            if saw_header {
                break;
            }
            // Tolerate stray blank lines between messages.
            continue;
        }
        saw_header = true;
        match parse_header(&line)? {
            LspHeader::ContentLength(len) => content_length = Some(len),
            LspHeader::ContentType => (),
        }
    }

    let content_length = content_length.ok_or_else(|| anyhow!("Missing content-length header"))?;
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body).await?;
    Ok(Some(String::from_utf8(body)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, split, DuplexStream, ReadHalf, WriteHalf};

    fn frame(v: &Value) -> String {
        let s = v.to_string();
        format!("Content-Length: {}\r\n\r\n{}", s.len(), s)
    }

    #[test]
    fn test_parse_header() {
        assert!(matches!(
            parse_header("Content-Length: 42\r\n").unwrap(),
            LspHeader::ContentLength(42)
        ));
        assert!(matches!(
            parse_header("content-length:7").unwrap(),
            LspHeader::ContentLength(7)
        ));
        assert!(matches!(
            parse_header("Content-Type: application/vscode-jsonrpc; charset=utf-8").unwrap(),
            LspHeader::ContentType
        ));
        assert!(parse_header("garbage").is_err());
        assert!(parse_header("Content-Length: abc").is_err());
    }

    #[tokio::test]
    async fn test_read_message_sequence_and_eof() {
        let a = json!({"jsonrpc": "2.0", "id": 1, "result": "héllo"});
        let b = json!({"jsonrpc": "2.0", "method": "x"});
        let input = format!(
            "{}Content-Type: application/vscode-jsonrpc\r\n{}",
            frame(&a),
            frame(&b)
        );
        let mut reader = BufReader::new(input.as_bytes());
        let m1: Value =
            serde_json::from_str(&read_message(&mut reader).await.unwrap().unwrap()).unwrap();
        assert_eq!(m1, a);
        let m2: Value =
            serde_json::from_str(&read_message(&mut reader).await.unwrap().unwrap()).unwrap();
        assert_eq!(m2, b);
        assert!(read_message(&mut reader).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_read_message_truncated() {
        let mut reader = BufReader::new("Content-Length: 10\r\n\r\n{}".as_bytes());
        assert!(read_message(&mut reader).await.is_err());
    }

    #[test]
    fn test_reply_to_server_request() {
        let r = reply_to_server_request(
            "workspace/configuration",
            Some(&json!({"items": [{"section": "a"}, {"section": "b"}]})),
            json!(7),
            None,
        );
        assert_eq!(
            r,
            json!({"jsonrpc": "2.0", "id": 7, "result": [null, null]})
        );
        let r = reply_to_server_request("client/registerCapability", None, json!("s"), None);
        assert_eq!(r, json!({"jsonrpc": "2.0", "id": "s", "result": null}));
        let r = reply_to_server_request("made/up", None, json!(1), None);
        assert_eq!(r, json!({"jsonrpc": "2.0", "id": 1, "result": null}));
    }

    /// The "backend" side of an in-memory connection.
    struct FakeBackend {
        reader: BufReader<ReadHalf<DuplexStream>>,
        writer: WriteHalf<DuplexStream>,
    }

    impl FakeBackend {
        async fn recv(&mut self) -> Value {
            let body = read_message(&mut self.reader).await.unwrap().unwrap();
            serde_json::from_str(&body).unwrap()
        }
        async fn send(&mut self, v: Value) {
            self.writer.write_all(frame(&v).as_bytes()).await.unwrap();
            self.writer.flush().await.unwrap();
        }
    }

    fn connect() -> (ClientForBackendServer, FakeBackend) {
        let (client_side, backend_side) = duplex(64 * 1024);
        let (cr, cw) = split(client_side);
        let (br, bw) = split(backend_side);
        let client = ClientForBackendServer::from_streams("fake".to_string(), cr, cw);
        (
            client,
            FakeBackend {
                reader: BufReader::new(br),
                writer: bw,
            },
        )
    }

    #[tokio::test]
    async fn test_dispatcher_skips_interleaved_traffic() {
        let (client, mut backend) = connect();
        let (ntx, mut nrx) = mpsc::unbounded_channel();
        client.set_notification_handler(ntx);

        let server = tokio::spawn(async move {
            let req = backend.recv().await;
            assert_eq!(req["method"], "textDocument/hover");
            let id = req["id"].clone();
            // Noise before the real response.
            backend
                .send(json!({"jsonrpc": "2.0", "method": "$/progress",
                             "params": {"token": "t", "value": {"kind": "begin"}}}))
                .await;
            backend
                .send(
                    json!({"jsonrpc": "2.0", "id": 900, "method": "workspace/configuration",
                             "params": {"items": [{}, {}, {}]}}),
                )
                .await;
            backend
                .send(
                    json!({"jsonrpc": "2.0", "id": 901, "method": "window/workDoneProgress/create",
                             "params": {"token": "t"}}),
                )
                .await;
            // The server->client requests must be answered.
            let r1 = backend.recv().await;
            assert_eq!(
                r1,
                json!({"jsonrpc": "2.0", "id": 900, "result": [null, null, null]})
            );
            let r2 = backend.recv().await;
            assert_eq!(r2, json!({"jsonrpc": "2.0", "id": 901, "result": null}));
            backend
                .send(json!({"jsonrpc": "2.0", "id": id,
                             "result": {"contents": {"kind": "markdown", "value": "fn main()"}}}))
                .await;
            backend
        });

        let hover = client
            .hover(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: Url::parse("file:///tmp/x.rs").unwrap(),
                    },
                    position: Position::new(0, 0),
                },
                work_done_progress_params: Default::default(),
            })
            .await
            .unwrap()
            .unwrap();
        match hover.contents {
            HoverContents::Markup(m) => assert_eq!(m.value, "fn main()"),
            other => panic!("unexpected hover {:?}", other),
        }
        let note = nrx.recv().await.unwrap();
        assert_eq!(note["method"], "$/progress");
        server.await.unwrap();
        assert_eq!(client.pending_requests(), 0);
    }

    #[tokio::test]
    async fn test_concurrent_requests_out_of_order() {
        let (client, mut backend) = connect();
        let server = tokio::spawn(async move {
            let a = backend.recv().await;
            let b = backend.recv().await;
            // Answer in reverse order, echoing the method name.
            for req in [b, a] {
                backend
                    .send(json!({"jsonrpc": "2.0", "id": req["id"], "result": req["method"]}))
                    .await;
            }
            backend
        });
        let (ra, rb) = tokio::join!(
            client.request("m/a", json!({})),
            client.request("m/b", json!({}))
        );
        assert_eq!(ra.unwrap(), json!("m/a"));
        assert_eq!(rb.unwrap(), json!("m/b"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_error_response_and_null_result() {
        let (client, mut backend) = connect();
        let server = tokio::spawn(async move {
            let a = backend.recv().await;
            backend
                .send(json!({"jsonrpc": "2.0", "id": a["id"],
                             "error": {"code": -32603, "message": "boom"}}))
                .await;
            let b = backend.recv().await;
            backend
                .send(json!({"jsonrpc": "2.0", "id": b["id"], "result": null}))
                .await;
            backend
        });
        assert!(client.request("m/a", json!({})).await.is_err());
        let refs = client
            .references(&ReferenceParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: Url::parse("file:///tmp/x.rs").unwrap(),
                    },
                    position: Position::new(0, 0),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: ReferenceContext {
                    include_declaration: true,
                },
            })
            .await
            .unwrap();
        assert!(refs.is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_request_timeout() {
        let (client, mut backend) = connect();
        let res = client
            .request_with_timeout("m/slow", json!({}), Duration::from_millis(50))
            .await;
        assert!(res.unwrap_err().to_string().contains("timed out"));
        assert_eq!(client.pending_requests(), 0);
        // A $/cancelRequest is sent for the abandoned request.
        let req = backend.recv().await;
        let cancel = backend.recv().await;
        assert_eq!(cancel["method"], "$/cancelRequest");
        assert_eq!(cancel["params"]["id"], req["id"]);
    }

    #[tokio::test]
    async fn test_backend_exit_fails_pending() {
        let (client, backend) = connect();
        let req = client.request("m/a", json!({}));
        drop(backend);
        assert!(req.await.is_err());
    }

    #[tokio::test]
    async fn test_spawned_fake_backend_process() {
        // A real child process through `new`: a shell script that ignores its
        // input, spews to stderr, then emits noise followed by the response for id 1.
        let resp = r#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}"#;
        let noise =
            r#"{"jsonrpc":"2.0","method":"window/logMessage","params":{"type":3,"message":"hi"}}"#;
        let script = format!(
            "for i in $(seq 1 10000); do echo 'stderr noise line' >&2; done; \
             printf 'Content-Length: {}\\r\\n\\r\\n%s' '{}'; \
             printf 'Content-Length: {}\\r\\n\\r\\n%s' '{}'; cat >/dev/null",
            noise.len(),
            noise,
            resp.len(),
            resp
        );
        // `new` splits args on whitespace, so run through a script file.
        let dir = std::env::temp_dir().join(format!("diff-lsp-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fake.sh");
        std::fs::write(&path, script).unwrap();
        let client = ClientForBackendServer::new(
            "sh".to_string(),
            Some(path.display().to_string()),
            dir.to_str().unwrap(),
        )
        .unwrap();
        let res = client.initialize().await.unwrap();
        assert_eq!(res.capabilities, ServerCapabilities::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
