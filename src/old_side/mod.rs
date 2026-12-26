//! Answers requests on removed (`-`) lines against the old version of the
//! files, off unless `initializationOptions.removedLines` is `"base"`.
//!
//! Removed lines aren't in the files the normal backends see, so each language
//! gets a second backend on the same root, started by the first request on one
//! of its removed lines.  In it the diff's files are open with their text at
//! the diff's base commit (see `git`), and locations it returns are mapped back
//! to the diff buffer and the files on disk (see `mapping`).

mod git;
mod mapping;

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use log::{info, warn};
use serde_json::Value;
use tokio::sync::{Mutex, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio::time::Instant;
use tower_lsp::lsp_types::request::GotoTypeDefinitionParams;
use tower_lsp::lsp_types::*;
use tower_lsp::Client;

use crate::backend_config::BackendConfigs;
use crate::backend_events::EditorSupport;
use crate::client::ClientForBackendServer;
use crate::parsers::utils::{delta_marker_width, InputLineNumber, LineType, ParsedDiff};
use crate::reverse_map::DiffLocationsMode;
use crate::server::spawn_configured_backend;
use crate::SupportedFileType;

pub use git::load_old_diff;
pub use mapping::{OldDiff, OldFile, OldVersion};

/// Limit on all the git commands for one diff.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long after its start a backend's empty results may mean "still loading".
const WARMUP: Duration = Duration::from_secs(60);
/// How long one request retries empty results during the warmup.
const WARMUP_RETRY: Duration = Duration::from_secs(8);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_INTERVAL: Duration = Duration::from_millis(250);

/// What to do for requests on removed lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RemovedLinesMode {
    /// Return nothing.
    #[default]
    Off,
    /// Ask a second backend that sees the files of the diff's base commit.
    Base,
}

impl RemovedLinesMode {
    /// Reads `initializationOptions.removedLines`.  An invalid value is logged
    /// and gives the default.
    pub fn from_initialization_options(options: Option<&Value>) -> Self {
        match options.and_then(|o| o.get("removedLines")) {
            None | Some(Value::Null) | Some(Value::Bool(false)) => RemovedLinesMode::Off,
            Some(Value::String(s)) if s.eq_ignore_ascii_case("off") => RemovedLinesMode::Off,
            Some(Value::String(s)) if s.eq_ignore_ascii_case("base") => RemovedLinesMode::Base,
            Some(other) => {
                warn!("Invalid removedLines option {}, using \"off\"", other);
                RemovedLinesMode::Off
            }
        }
    }
}

struct RunningBackend {
    client: ClientForBackendServer,
    started: Instant,
    /// Whether it has given a non-empty result.
    warm: std::sync::atomic::AtomicBool,
    /// Open documents, with their version and text.
    open: BTreeMap<Url, (i32, String)>,
    /// The diff `open` is for.
    synced: Option<Arc<OldDiff>>,
}

impl RunningBackend {
    fn new(client: ClientForBackendServer) -> Self {
        RunningBackend {
            client,
            started: Instant::now(),
            warm: false.into(),
            open: BTreeMap::new(),
            synced: None,
        }
    }

    fn is_synced(&self, old: &Arc<OldDiff>) -> bool {
        self.synced.as_ref().is_some_and(|s| Arc::ptr_eq(s, old))
    }

    async fn notify(&self, method: &str, params: impl serde::Serialize) {
        if let Err(e) = self.client.notify(method, params).await {
            warn!(
                "Old-side {}: {} failed: {}",
                self.client.lsp_command, method, e
            );
        }
    }

    /// Makes the open documents those of `old`.
    async fn sync(&mut self, file_type: SupportedFileType, old: Arc<OldDiff>) {
        let wanted = old.overlays(file_type);
        let mut open = std::mem::take(&mut self.open);
        for (uri, text) in wanted {
            let version = match open.remove(&uri) {
                Some((version, current)) if current == text => version,
                Some((version, _)) => {
                    let version = version.saturating_add(1);
                    let params = DidChangeTextDocumentParams {
                        text_document: VersionedTextDocumentIdentifier::new(uri.clone(), version),
                        content_changes: vec![TextDocumentContentChangeEvent {
                            range: None,
                            range_length: None,
                            text: text.clone(),
                        }],
                    };
                    self.notify("textDocument/didChange", params).await;
                    version
                }
                None => {
                    let language_id = language_id(file_type, uri.path()).to_string();
                    let item = TextDocumentItem::new(uri.clone(), language_id, 1, text.clone());
                    let params = DidOpenTextDocumentParams {
                        text_document: item,
                    };
                    self.notify("textDocument/didOpen", params).await;
                    1
                }
            };
            self.open.insert(uri, (version, text));
        }
        for uri in open.into_keys() {
            let params = DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri },
            };
            self.notify("textDocument/didClose", params).await;
        }
        self.synced = Some(old);
    }
}

fn language_id(file_type: SupportedFileType, path: &str) -> &'static str {
    match file_type {
        SupportedFileType::Rust => "rust",
        SupportedFileType::Go => "go",
        SupportedFileType::Python => "python",
        SupportedFileType::TypeScript if path.ends_with(".tsx") => "typescriptreact",
        SupportedFileType::TypeScript => "typescript",
        SupportedFileType::JavaScript if path.ends_with(".jsx") => "javascriptreact",
        SupportedFileType::JavaScript => "javascript",
        SupportedFileType::C => "c",
        SupportedFileType::Cpp => "cpp",
        SupportedFileType::Java => "java",
        SupportedFileType::Ruby => "ruby",
        SupportedFileType::Haskell => "haskell",
    }
}

#[derive(Default)]
enum BackendState {
    #[default]
    NotStarted,
    Running(Box<RunningBackend>),
    /// Reported to the user; not retried.
    Failed,
}

type Slot = Arc<RwLock<BackendState>>;
/// The diff it was made from, and `None` if no base commit matches it.
type LoadedDiff = (Arc<ParsedDiff>, Option<Arc<OldDiff>>);

/// The old side of the diffs in one project root.
pub struct OldSide {
    client: Client,
    root: String,
    mode: StdMutex<RemovedLinesMode>,
    /// Same as for the normal backends.
    config: StdMutex<(BackendConfigs, EditorSupport)>,
    slots: StdMutex<HashMap<SupportedFileType, Slot>>,
    /// By diff buffer.
    diffs: Mutex<HashMap<Url, LoadedDiff>>,
}

impl std::fmt::Debug for OldSide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OldSide")
            .field("root", &self.root)
            .field("mode", &self.mode())
            .finish()
    }
}

impl OldSide {
    pub fn new(client: Client, root: String) -> Self {
        // Backends get the canonical root (see `ClientForBackendServer::new`),
        // and only see an open document as theirs if its path matches.
        let root = std::fs::canonicalize(&root)
            .ok()
            .and_then(|p| p.into_os_string().into_string().ok())
            .unwrap_or(root);
        OldSide {
            client,
            root,
            mode: StdMutex::new(RemovedLinesMode::default()),
            config: StdMutex::default(),
            slots: StdMutex::new(HashMap::new()),
            diffs: Mutex::new(HashMap::new()),
        }
    }

    pub fn mode(&self) -> RemovedLinesMode {
        *self.mode.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_mode(&self, mode: RemovedLinesMode) {
        info!("Removed lines mode: {:?}", mode);
        *self.mode.lock().unwrap_or_else(|e| e.into_inner()) = mode;
    }

    pub fn configure(&self, configs: BackendConfigs, editor: EditorSupport) {
        *self.config.lock().unwrap_or_else(|e| e.into_inner()) = (configs, editor);
    }

    /// Stops the running backends.
    pub async fn shutdown(&self) {
        let slots: Vec<Slot> = {
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            slots.drain().map(|(_, slot)| slot).collect()
        };
        let mut tasks = tokio::task::JoinSet::new();
        for slot in slots {
            tasks.spawn(async move {
                if let BackendState::Running(backend) = &*slot.read().await {
                    backend.client.shutdown().await;
                }
            });
        }
        // A backend that is still starting holds its slot; don't wait for it.
        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
    }

    fn slot(&self, file_type: SupportedFileType) -> Slot {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.entry(file_type).or_default().clone()
    }

    /// Test hook: use an already initialized `client` for `file_type`.
    pub async fn set_backend(&self, file_type: SupportedFileType, client: ClientForBackendServer) {
        let slot = self.slot(file_type);
        *slot.write().await = BackendState::Running(Box::new(RunningBackend::new(client)));
    }

    /// Prepares a request at `params`, a position in `diff`'s buffer.  `None`
    /// if that isn't on a removed line, the base commit of the diff can't be
    /// found or the language's backend doesn't start.
    pub async fn query(
        self: &Arc<Self>,
        diff: Arc<ParsedDiff>,
        params: &TextDocumentPositionParams,
        mode: DiffLocationsMode,
    ) -> Option<OldSideQuery> {
        let input = InputLineNumber::new(params.position.line);
        let (filename, line) = diff.lines_map.get(&input)?;
        if line.line_type != LineType::Removed {
            return None;
        }
        let file_type = SupportedFileType::from_filename(filename.clone())?;
        let marker_width = delta_marker_width(&line.line).unwrap_or(diff.marker_width);
        let position = Position {
            line: diff.old_lines.get(&input)?.0.checked_sub(1)?,
            character: params.position.character.saturating_sub(marker_width),
        };

        let diff_uri = params.text_document.uri.clone();
        let filename = filename.clone();
        let this = self.clone();
        // A task of its own, so that an editor cancelling the request (e.g. a
        // hover when the cursor moves) doesn't stop a backend that's starting.
        let (old, uri, backend) = tokio::spawn(async move {
            let old = this.old_diff(&diff_uri, diff).await?;
            let uri = old.old_uri(&filename)?;
            let backend = this.synced_backend(file_type, &old).await?;
            Some((old, uri, backend))
        })
        .await
        .ok()??;
        Some(OldSideQuery {
            backend,
            old,
            file_type,
            position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position,
            },
            diff_uri: params.text_document.uri.clone(),
            mode,
        })
    }

    async fn old_diff(&self, uri: &Url, diff: Arc<ParsedDiff>) -> Option<Arc<OldDiff>> {
        let mut diffs = self.diffs.lock().await;
        if let Some((loaded_from, old)) = diffs.get(uri) {
            if Arc::ptr_eq(loaded_from, &diff) {
                return old.clone();
            }
        }
        let old = tokio::time::timeout(GIT_TIMEOUT, load_old_diff(&self.root, &diff))
            .await
            .unwrap_or_else(|_| {
                warn!("Reading the old side of {} from git timed out", uri);
                None
            })
            .map(Arc::new);
        diffs.insert(uri.clone(), (diff, old.clone()));
        old
    }

    /// The backend for `file_type`, started if needed, with the files of `old`
    /// open.  They stay so while the guard is held.
    async fn synced_backend(
        &self,
        file_type: SupportedFileType,
        old: &Arc<OldDiff>,
    ) -> Option<OwnedRwLockReadGuard<BackendState, RunningBackend>> {
        let slot = self.slot(file_type);
        let state = slot.clone().read_owned().await;
        let synced = OwnedRwLockReadGuard::try_map(state, |state| match state {
            BackendState::Running(backend) if backend.is_synced(old) => Some(&**backend),
            _ => None,
        });
        match synced {
            Ok(backend) => return Some(backend),
            // Release the read lock before taking the write lock.
            Err(state) => drop(state),
        }

        let mut state = slot.write_owned().await;
        if matches!(*state, BackendState::NotStarted) {
            *state = match self.start(file_type).await {
                Some(client) => BackendState::Running(Box::new(RunningBackend::new(client))),
                None => BackendState::Failed,
            };
        }
        let BackendState::Running(backend) = &mut *state else {
            return None;
        };
        if !backend.is_synced(old) {
            backend.sync(file_type, old.clone()).await;
        }
        let state = OwnedRwLockWriteGuard::downgrade(state);
        OwnedRwLockReadGuard::try_map(state, |state| match state {
            BackendState::Running(backend) => Some(&**backend),
            _ => None,
        })
        .ok()
    }

    /// No notification handler is set, so its diagnostics go nowhere.
    async fn start(&self, file_type: SupportedFileType) -> Option<ClientForBackendServer> {
        let (config, editor) = {
            let config = self.config.lock().unwrap_or_else(|e| e.into_inner());
            (config.0.get(file_type), config.1.clone())
        };
        if config.disabled {
            info!("Backend for {:?} is disabled", file_type);
            return None;
        }
        info!("Starting old-side backend for {:?}", file_type);
        let error = match spawn_configured_backend(file_type, &self.root, &config) {
            Ok(client) => match client.initialize_for(&editor).await {
                Ok(_) => {
                    client.initialized().await;
                    return Some(client);
                }
                Err(e) => format!("{} failed to initialize: {}", client.lsp_command, e),
            },
            Err(failure) => format!("{} {}", failure.command, failure.reason),
        };
        warn!("Old-side backend for {:?}: {}", file_type, error);
        self.client
            .show_message(
                MessageType::WARNING,
                format!("{}; no results on removed lines", error),
            )
            .await;
        None
    }
}

/// A request on a removed line, ready to be sent.
pub struct OldSideQuery {
    backend: OwnedRwLockReadGuard<BackendState, RunningBackend>,
    old: Arc<OldDiff>,
    file_type: SupportedFileType,
    position: TextDocumentPositionParams,
    diff_uri: Url,
    mode: DiffLocationsMode,
}

impl OldSideQuery {
    /// Sends a request, repeating it while the backend may still be loading
    /// the project and has nothing to say.
    async fn ask<T, F>(&self, mut request: impl FnMut() -> F) -> Option<T>
    where
        F: Future<Output = anyhow::Result<Option<T>>>,
    {
        use std::sync::atomic::Ordering;
        let give_up = (Instant::now() + WARMUP_RETRY).min(self.backend.started + WARMUP);
        loop {
            match request().await {
                Ok(Some(result)) => {
                    self.backend.warm.store(true, Ordering::Relaxed);
                    return Some(result);
                }
                Ok(None) => {}
                Err(e) => warn!("Old-side backend request failed: {:?}", e),
            }
            if self.backend.warm.load(Ordering::Relaxed) || Instant::now() >= give_up {
                return None;
            }
            tokio::time::sleep(RETRY_INTERVAL).await;
        }
    }

    fn map_locations(&self, locations: Vec<Location>) -> Option<Vec<Location>> {
        let mapped = self
            .old
            .map_locations(self.file_type, locations, &self.diff_uri, self.mode);
        (!mapped.is_empty()).then_some(mapped)
    }

    pub async fn hover(&self, params: HoverParams) -> Option<Hover> {
        let params = HoverParams {
            text_document_position_params: self.position.clone(),
            ..params
        };
        let hover = self
            .ask(|| self.backend.client.hover(params.clone()))
            .await?;
        // The backend's range is in the old file, not the diff buffer.
        Some(Hover {
            range: None,
            ..hover
        })
    }

    pub async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Option<GotoDefinitionResponse> {
        let params = GotoDefinitionParams {
            text_document_position_params: self.position.clone(),
            ..params
        };
        let locations = self
            .ask(|| async {
                let response = self.backend.client.goto_definition(&params).await?;
                Ok(definition_locations(response))
            })
            .await?;
        self.map_locations(locations)
            .map(GotoDefinitionResponse::Array)
    }

    pub async fn goto_type_definition(
        &self,
        params: GotoTypeDefinitionParams,
    ) -> Option<GotoDefinitionResponse> {
        let params = GotoTypeDefinitionParams {
            text_document_position_params: self.position.clone(),
            ..params
        };
        let locations = self
            .ask(|| async {
                let response = self.backend.client.goto_type_definition(&params).await?;
                Ok(definition_locations(response))
            })
            .await?;
        self.map_locations(locations)
            .map(GotoDefinitionResponse::Array)
    }

    pub async fn references(&self, params: ReferenceParams) -> Option<Vec<Location>> {
        let params = ReferenceParams {
            text_document_position: self.position.clone(),
            ..params
        };
        let locations = self
            .ask(|| async {
                let locations = self.backend.client.references(&params).await?;
                Ok(locations.filter(|l| !l.is_empty()))
            })
            .await?;
        self.map_locations(locations)
    }
}

/// The locations in a goto-(type-)definition response, `None` if it's empty.
fn definition_locations(response: Option<GotoDefinitionResponse>) -> Option<Vec<Location>> {
    let locations = match response? {
        GotoDefinitionResponse::Scalar(location) => vec![location],
        GotoDefinitionResponse::Array(locations) => locations,
        GotoDefinitionResponse::Link(links) => links
            .into_iter()
            .map(|link| Location::new(link.target_uri, link.target_selection_range))
            .collect(),
    };
    (!locations.is_empty()).then_some(locations)
}
