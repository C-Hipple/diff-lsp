//! Relays progress and messages from the backends to the editor, and derives what to
//! declare to the backends from what the editor supports.
//!
//! Backends choose their own progress tokens, so two of them can use the same one, and
//! one backend can use a token again after ending it.  Every `begin` therefore gets a
//! fresh token here, which the editor is asked to create before it sees any progress.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use log::{debug, info, warn};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinSet;
use tower_lsp::lsp_types::notification::Progress;
use tower_lsp::lsp_types::request::WorkDoneProgressCreate;
use tower_lsp::lsp_types::*;
use tower_lsp::Client;

/// How long the editor may take to answer `window/workDoneProgress/create`
/// before that progress is dropped.
const CREATE_TIMEOUT: Duration = Duration::from_secs(60);

/// The editor capabilities that decide what is declared to the backends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorSupport {
    pub hover_formats: Vec<MarkupKind>,
    pub work_done_progress: bool,
}

impl Default for EditorSupport {
    fn default() -> Self {
        EditorSupport {
            hover_formats: vec![MarkupKind::Markdown, MarkupKind::PlainText],
            work_done_progress: false,
        }
    }
}

impl EditorSupport {
    pub fn from_capabilities(capabilities: &ClientCapabilities) -> Self {
        let default = Self::default();
        EditorSupport {
            hover_formats: capabilities
                .text_document
                .as_ref()
                .and_then(|t| t.hover.as_ref())
                .and_then(|h| h.content_format.clone())
                .filter(|formats| !formats.is_empty())
                .unwrap_or(default.hover_formats),
            work_done_progress: capabilities
                .window
                .as_ref()
                .and_then(|w| w.work_done_progress)
                .unwrap_or(default.work_done_progress),
        }
    }

    pub fn hover_capabilities(&self) -> HoverClientCapabilities {
        HoverClientCapabilities {
            content_format: Some(self.hover_formats.clone()),
            ..Default::default()
        }
    }

    pub fn window_capabilities(&self) -> Option<WindowClientCapabilities> {
        self.work_done_progress.then(|| WindowClientCapabilities {
            work_done_progress: Some(true),
            ..Default::default()
        })
    }
}

/// A notification together with the backend it came from.
#[derive(Debug)]
pub struct BackendEvent {
    /// Unique per backend process: two backends can run the same command.
    backend_id: u64,
    backend_name: Arc<str>,
    /// `None` once the backend's output has closed.
    pub notification: Option<Value>,
}

/// Returns a sender for `ClientForBackendServer::set_notification_handler` whose
/// notifications arrive on `events` labelled with the backend's name.
pub fn labelled_sender(
    command: &str,
    events: UnboundedSender<BackendEvent>,
) -> UnboundedSender<Value> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let backend_id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let backend_name: Arc<str> = Path::new(command)
        .file_name()
        .map_or(command.into(), |name| name.to_string_lossy())
        .into();
    let (tx, mut rx) = unbounded_channel();
    tokio::spawn(async move {
        loop {
            let notification = rx.recv().await;
            let closed = notification.is_none();
            let event = BackendEvent {
                backend_id,
                backend_name: backend_name.clone(),
                notification,
            };
            if events.send(event).is_err() || closed {
                break;
            }
        }
    });
    tx
}

/// Starts the task that relays progress and messages.  The editor must be initialized.
/// It has its own queue, so a slow editor never holds up the backend readers.
pub fn start_forwarder(client: Client, support: &EditorSupport) -> UnboundedSender<BackendEvent> {
    let (tx, rx) = unbounded_channel();
    let forwarder = Forwarder {
        client,
        work_done_progress: support.work_done_progress,
        next_seq: 1,
        active: HashMap::new(),
        tasks: BTreeMap::new(),
        creating: JoinSet::new(),
    };
    tokio::spawn(forwarder.run(rx));
    tx
}

/// One progress as shown by the editor, holding what is still to be sent for it.
struct Task {
    token: ProgressToken,
    /// Whether the editor has accepted the token; nothing is sent before that.
    created: bool,
    begin: Option<WorkDoneProgressBegin>,
    report: Option<WorkDoneProgressReport>,
    end: Option<WorkDoneProgressEnd>,
}

struct Forwarder {
    client: Client,
    work_done_progress: bool,
    next_seq: u64,
    /// (backend id, backend's token) -> key in `tasks`, for progress that hasn't ended.
    active: HashMap<(u64, ProgressToken), u64>,
    tasks: BTreeMap<u64, Task>,
    /// Outstanding create requests: the key in `tasks` and whether it was accepted.
    creating: JoinSet<(u64, bool)>,
}

impl Forwarder {
    async fn run(mut self, mut rx: UnboundedReceiver<BackendEvent>) {
        loop {
            tokio::select! {
                event = rx.recv() => {
                    let Some(event) = event else { break };
                    self.handle(event).await;
                    // Catch up before sending, so an editor that fell behind gets
                    // only the latest report.
                    while let Ok(event) = rx.try_recv() {
                        self.handle(event).await;
                    }
                }
                Some(Ok((seq, accepted))) = self.creating.join_next() => {
                    if accepted {
                        if let Some(task) = self.tasks.get_mut(&seq) {
                            task.created = true;
                        }
                    } else {
                        self.tasks.remove(&seq);
                        self.active.retain(|_, s| *s != seq);
                    }
                }
            }
            self.send_pending().await;
        }
    }

    async fn handle(&mut self, event: BackendEvent) {
        let name = &event.backend_name;
        let Some(mut msg) = event.notification else {
            self.end_all(event.backend_id, name);
            return;
        };
        let params = msg.get_mut("params").map(Value::take).unwrap_or_default();
        match msg.get("method").and_then(Value::as_str) {
            Some("$/progress") if self.work_done_progress => {
                // Partial results also use $/progress; they don't parse and are skipped.
                if let Some(params) = parse::<ProgressParams>(name, params) {
                    self.progress(event.backend_id, name, params);
                }
            }
            Some("window/showMessage") => {
                if let Some(params) = parse::<ShowMessageParams>(name, params) {
                    info!("[{}] {}", name, params.message);
                    self.client
                        .show_message(params.typ, format!("{}: {}", name, params.message))
                        .await;
                }
            }
            // Only logged: gopls alone sends pages of these while loading.
            Some("window/logMessage") => {
                if let Some(params) = parse::<LogMessageParams>(name, params) {
                    match params.typ {
                        MessageType::ERROR | MessageType::WARNING => {
                            warn!("[{}] {}", name, params.message)
                        }
                        MessageType::INFO => info!("[{}] {}", name, params.message),
                        _ => debug!("[{}] {}", name, params.message),
                    }
                }
            }
            _ => {}
        }
    }

    fn progress(&mut self, backend_id: u64, name: &str, params: ProgressParams) {
        let ProgressParamsValue::WorkDone(value) = params.value;
        let key = (backend_id, params.token);
        match value {
            WorkDoneProgress::Begin(begin) => {
                self.end(&key, WorkDoneProgressEnd::default());
                self.begin(key, name, begin);
            }
            WorkDoneProgress::Report(new) => {
                let task = self.active.get(&key).and_then(|s| self.tasks.get_mut(s));
                if let Some(task) = task {
                    // A field left out of a report keeps its previous value.
                    let old = task.report.take().unwrap_or_default();
                    task.report = Some(WorkDoneProgressReport {
                        cancellable: None,
                        message: new.message.or(old.message),
                        percentage: new.percentage.or(old.percentage),
                    });
                }
            }
            WorkDoneProgress::End(end) => self.end(&key, end),
        }
    }

    fn begin(&mut self, key: (u64, ProgressToken), name: &str, begin: WorkDoneProgressBegin) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let backend_token = match &key.1 {
            NumberOrString::Number(n) => n.to_string(),
            NumberOrString::String(s) => s.clone(),
        };
        let token = NumberOrString::String(format!("{}/{}/{}", name, seq, backend_token));
        self.active.insert(key, seq);
        self.tasks.insert(
            seq,
            Task {
                token: token.clone(),
                created: false,
                begin: Some(WorkDoneProgressBegin {
                    title: format!("{}: {}", name, begin.title),
                    // tower-lsp has no handler for the editor's cancel notification.
                    cancellable: Some(false),
                    ..begin
                }),
                report: None,
                end: None,
            },
        );

        let client = self.client.clone();
        self.creating.spawn(async move {
            let params = WorkDoneProgressCreateParams {
                token: token.clone(),
            };
            let request = client.send_request::<WorkDoneProgressCreate>(params);
            let accepted = match tokio::time::timeout(CREATE_TIMEOUT, request).await {
                Ok(Ok(())) => true,
                Ok(Err(e)) => {
                    info!("Editor refused progress {:?}: {}", token, e);
                    false
                }
                Err(_) => {
                    info!("Editor didn't answer the create for progress {:?}", token);
                    false
                }
            };
            (seq, accepted)
        });
    }

    fn end(&mut self, key: &(u64, ProgressToken), end: WorkDoneProgressEnd) {
        let seq = self.active.remove(key);
        if let Some(task) = seq.and_then(|s| self.tasks.get_mut(&s)) {
            task.end = Some(end);
        }
    }

    /// Ends whatever a stopped backend left running.
    fn end_all(&mut self, backend_id: u64, name: &str) {
        let keys: Vec<_> = self
            .active
            .keys()
            .filter(|(id, _)| *id == backend_id)
            .cloned()
            .collect();
        for key in keys {
            let message = Some(format!("{} stopped", name));
            self.end(&key, WorkDoneProgressEnd { message });
        }
    }

    async fn send_pending(&mut self) {
        for task in self.tasks.values_mut().filter(|t| t.created) {
            let steps = [
                task.begin.take().map(WorkDoneProgress::Begin),
                task.report.take().map(WorkDoneProgress::Report),
                task.end.clone().map(WorkDoneProgress::End),
            ];
            for step in steps.into_iter().flatten() {
                self.client
                    .send_notification::<Progress>(ProgressParams {
                        token: task.token.clone(),
                        value: ProgressParamsValue::WorkDone(step),
                    })
                    .await;
            }
        }
        self.tasks.retain(|_, t| !(t.created && t.end.is_some()));
    }
}

fn parse<T: DeserializeOwned>(name: &str, params: Value) -> Option<T> {
    serde_json::from_value(params)
        .map_err(|e| debug!("[{}] skipping notification: {}", name, e))
        .ok()
}
