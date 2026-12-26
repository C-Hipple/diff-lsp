//! Process lifecycle: noticing backends that exit, stopping them when the
//! editor is done, and ending diff-lsp itself on `exit` or a closed stdin.

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::Duration;

use log::{info, warn};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::{Mutex, Notify, RwLock};
use tokio::task::JoinSet;
use tower_lsp::jsonrpc::Request;
use tower_lsp::lsp_types::MessageType;
use tower_lsp::Client;
use tower_service::Service;

use crate::server::{BackendFailure, BackendHandle, BackendsMap};
use crate::SupportedFileType;

/// How often a crashing backend is restarted before it's disabled.
pub const MAX_RESTARTS: u32 = 3;
/// A backend that ran for this long before crashing starts a new count.
const STABLE_UPTIME: Duration = Duration::from_secs(10 * 60);
/// How long requests still running at `exit` get to finish.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Handles backends that exit on their own. Cheap to clone, so a watcher task
/// per backend can share it with the server.
#[derive(Debug, Clone)]
pub struct BackendExits {
    client: Client,
    backends: Arc<RwLock<BackendsMap>>,
    failed: Arc<Mutex<HashSet<SupportedFileType>>>,
    /// Crashes per backend. An entry means it's restarted on demand.
    crashes: Arc<StdMutex<HashMap<SupportedFileType, u32>>>,
}

impl BackendExits {
    pub fn new(
        client: Client,
        backends: Arc<RwLock<BackendsMap>>,
        failed: Arc<Mutex<HashSet<SupportedFileType>>>,
    ) -> Self {
        BackendExits {
            client,
            backends,
            failed,
            crashes: Default::default(),
        }
    }

    /// Whether this backend ran earlier in the session and crashed.
    pub fn has_crashed(&self, file_type: SupportedFileType) -> bool {
        self.crashes.lock().unwrap().contains_key(&file_type)
    }

    fn record_crash(&self, file_type: SupportedFileType, uptime: Duration) -> u32 {
        let mut crashes = self.crashes.lock().unwrap();
        let count = crashes.entry(file_type).or_insert(0);
        if uptime >= STABLE_UPTIME {
            *count = 0;
        }
        *count += 1;
        *count
    }

    /// Calls [`Self::handle_exit`] as soon as `backend` exits.
    pub fn watch(&self, file_type: SupportedFileType, backend: &BackendHandle) {
        let mut exited = backend.exit_watch();
        let exits = self.clone();
        tokio::spawn(async move {
            let _ = exited.wait_for(|exited| *exited).await;
            exits.handle_exit(file_type).await;
        });
    }

    /// Drops the handle of an exited backend and tells the user. Does nothing
    /// if the exit was already handled or the backend was stopped on purpose.
    pub async fn handle_exit(&self, file_type: SupportedFileType) {
        let (backend, count) = {
            let mut backends = self.backends.write().await;
            if !backends.get(&file_type).is_some_and(|b| b.has_exited()) {
                return;
            }
            let Some(backend) = backends.remove(&file_type) else {
                return;
            };
            // Recorded before the lock is released: a missing handle without a
            // crash entry means "never started".
            let count = self.record_crash(file_type, backend.uptime());
            if count > MAX_RESTARTS {
                self.failed.lock().await.insert(file_type);
            }
            (backend, count)
        };
        let message = if count > MAX_RESTARTS {
            BackendFailure {
                file_type,
                command: backend.lsp_command.clone(),
                reason: format!("crashed {} times", count),
            }
            .user_message()
        } else {
            format!(
                "{} exited unexpectedly; it will be restarted when next needed",
                backend.lsp_command
            )
        };
        warn!("{}", message);
        self.client
            .show_message(MessageType::WARNING, message)
            .await;
    }
}

/// Stops every backend, concurrently. Takes them out of the map first, so
/// their exit isn't reported as a crash.
pub async fn shutdown_backends(backends: &RwLock<BackendsMap>) {
    let stopping: Vec<BackendHandle> = backends.write().await.drain().map(|(_, b)| b).collect();
    let mut tasks = JoinSet::new();
    for backend in stopping {
        tasks.spawn(async move { backend.shutdown().await });
    }
    while tasks.join_next().await.is_some() {}
}

/// The `languageId` for a source file that diff-lsp opens by itself.
pub fn language_id(file_type: SupportedFileType, filename: &str) -> &'static str {
    match file_type {
        SupportedFileType::Rust => "rust",
        SupportedFileType::Go => "go",
        SupportedFileType::Python => "python",
        SupportedFileType::TypeScript if filename.ends_with(".tsx") => "typescriptreact",
        SupportedFileType::TypeScript => "typescript",
        SupportedFileType::JavaScript if filename.ends_with(".jsx") => "javascriptreact",
        SupportedFileType::JavaScript => "javascript",
        SupportedFileType::C => "c",
        SupportedFileType::Cpp => "cpp",
        SupportedFileType::Java => "java",
        SupportedFileType::Ruby => "ruby",
        SupportedFileType::Haskell => "haskell",
    }
}

/// Set once the editor sent `exit` or closed stdin.
///
/// tower-lsp only stops serving at the end of stdin, so after `exit` it would
/// wait for as long as the editor holds the pipe open. [`Self::service`]
/// notices `exit`, and [`Self::reader`] then reports the end of the input.
#[derive(Debug, Clone, Default)]
pub struct StopSignal {
    stopped: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl StopSignal {
    fn stop(&self) {
        if !self.stopped.swap(true, Ordering::Relaxed) {
            // Stores a permit, so it isn't lost if nobody is waiting yet.
            self.notify.notify_one();
        }
    }

    pub fn service<S>(&self, inner: S) -> StoppingService<S> {
        StoppingService {
            inner,
            signal: self.clone(),
        }
    }

    pub fn reader<R>(&self, inner: R) -> StoppingReader<R> {
        StoppingReader {
            inner,
            signal: self.clone(),
        }
    }

    /// Runs `serve` to its end, but only for a short while once stopped.
    pub async fn run(&self, serve: impl std::future::Future<Output = ()>) {
        tokio::select! {
            _ = serve => {}
            _ = async {
                self.notify.notified().await;
                tokio::time::sleep(DRAIN_TIMEOUT).await;
            } => info!("Dropping requests still running at exit"),
        }
    }
}

pub struct StoppingService<S> {
    inner: S,
    signal: StopSignal,
}

impl<S: Service<Request>> Service<Request> for StoppingService<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request) -> Self::Future {
        if req.method() == "exit" {
            info!("Received exit");
            self.signal.stop();
        }
        self.inner.call(req)
    }
}

pub struct StoppingReader<R> {
    inner: R,
    signal: StopSignal,
}

impl<R: AsyncRead + Unpin> AsyncRead for StoppingReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.signal.stopped.load(Ordering::Relaxed) {
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(res, Poll::Ready(Ok(()))) && buf.filled().len() == before {
            info!("stdin closed");
            self.signal.stop();
        }
        res
    }
}
