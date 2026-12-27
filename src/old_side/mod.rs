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

use crate::backend_config::BackendConfig;
use crate::backend_events::EditorSupport;
use crate::client::ClientForBackendServer;
use crate::client_context::SessionRoot;
use crate::documents::read_source;
use crate::lifecycle::{crash_count, MAX_RESTARTS};
use crate::parsers::utils::{delta_marker_width, InputLineNumber, LineType, ParsedDiff};
use crate::reverse_map::DiffLocationsMode;
use crate::server::spawn_configured_backend;
use crate::SupportedFileType;

pub use git::load_old_diff;
pub use mapping::{OldDiff, OldFile, OldVersion};

/// Limit on all the git commands for one diff.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait before looking again for a base commit that wasn't found.
/// A `git fetch` may bring it in.
pub const BASE_RETRY_INTERVAL: Duration = Duration::from_secs(3);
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

#[derive(Debug)]
struct RunningBackend {
    client: ClientForBackendServer,
    /// How often it crashed before this start.
    crashes: u32,
    /// Whether it has given a non-empty result.
    warm: std::sync::atomic::AtomicBool,
    /// The diff whose files are open in it, and its buffer.
    synced: Option<(Url, Arc<OldDiff>)>,
}

impl RunningBackend {
    fn new(client: ClientForBackendServer, crashes: u32) -> Self {
        RunningBackend {
            client,
            crashes,
            warm: false.into(),
            synced: None,
        }
    }

    /// Whether it's running with the files of `old` open.
    fn is_ready(&self, old: &Arc<OldDiff>) -> bool {
        !self.client.has_exited()
            && self
                .synced
                .as_ref()
                .is_some_and(|(_, synced)| Arc::ptr_eq(synced, old))
    }

    /// Whether the files of some version of the diff buffer `uri` are open.
    fn has_open(&self, uri: &Url) -> bool {
        self.synced
            .as_ref()
            .is_some_and(|(synced, _)| synced == uri)
    }

    /// Makes the open documents those of `old`, the diff in the buffer `uri`.
    async fn sync(&mut self, file_type: SupportedFileType, uri: &Url, old: Arc<OldDiff>) {
        match self
            .client
            .sync_texts(file_type, &old.overlays(file_type))
            .await
        {
            Ok(()) => self.synced = Some((uri.clone(), old)),
            Err(e) => warn!("Old-side {}: {}", self.client.lsp_command, e),
        }
    }

    async fn close_all(&mut self, file_type: SupportedFileType) {
        self.synced = None;
        if let Err(e) = self.client.sync_texts(file_type, &BTreeMap::new()).await {
            warn!("Old-side {}: {}", self.client.lsp_command, e);
        }
    }
}

#[derive(Debug, Default)]
enum BackendState {
    #[default]
    NotStarted,
    Running(Box<RunningBackend>),
    /// Reported to the user; not retried.
    Failed,
}

type Slot = Arc<RwLock<BackendState>>;

#[derive(Debug)]
struct LoadedDiff {
    from: Arc<ParsedDiff>,
    /// `None` if no base commit matched.
    old: Option<Arc<OldDiff>>,
    at: Instant,
}

/// The old side of the diffs in one project root.
#[derive(Debug)]
pub struct OldSide {
    client: Client,
    root: Arc<SessionRoot>,
    mode: StdMutex<RemovedLinesMode>,
    slots: StdMutex<HashMap<SupportedFileType, Slot>>,
    /// By diff buffer.
    diffs: Mutex<HashMap<Url, LoadedDiff>>,
}

impl OldSide {
    pub fn new(client: Client, root: Arc<SessionRoot>) -> Self {
        OldSide {
            client,
            root,
            mode: StdMutex::new(RemovedLinesMode::default()),
            slots: StdMutex::new(HashMap::new()),
            diffs: Mutex::new(HashMap::new()),
        }
    }

    /// A backend only sees an open document as its own under this root.
    fn root(&self) -> &str {
        self.root.backend()
    }

    pub fn mode(&self) -> RemovedLinesMode {
        *self.mode.lock().unwrap()
    }

    pub fn set_mode(&self, mode: RemovedLinesMode) {
        info!("Removed lines mode: {:?}", mode);
        *self.mode.lock().unwrap() = mode;
    }

    /// Stops the running backends.
    pub async fn shutdown(&self) {
        let slots: Vec<Slot> = {
            let mut slots = self.slots.lock().unwrap();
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
        let mut slots = self.slots.lock().unwrap();
        slots.entry(file_type).or_default().clone()
    }

    /// Test hook: use an already initialized `client` for `file_type`.
    pub async fn set_backend(&self, file_type: SupportedFileType, client: ClientForBackendServer) {
        let slot = self.slot(file_type);
        *slot.write().await = BackendState::Running(Box::new(RunningBackend::new(client, 0)));
    }

    /// Prepares a request at `params`, a position in `diff`'s buffer.  `None`
    /// if that isn't on a removed line, the base commit of the diff can't be
    /// found or the language's backend doesn't start.  `config` and `editor`
    /// are what the normal backends are started with.
    pub async fn query(
        self: &Arc<Self>,
        diff: Arc<ParsedDiff>,
        params: &TextDocumentPositionParams,
        mode: DiffLocationsMode,
        config: impl FnOnce(SupportedFileType) -> BackendConfig,
        editor: EditorSupport,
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
        let config = config(file_type);
        let this = self.clone();
        // A task of its own, so that an editor cancelling the request (e.g. a
        // hover when the cursor moves) doesn't stop a backend that's starting.
        let (old, uri, backend) = tokio::spawn(async move {
            let old = this.old_diff(&diff_uri, diff).await?;
            let uri = old.old_uri(&filename)?;
            let backend = this
                .synced_backend(file_type, &diff_uri, &old, &config, &editor)
                .await?;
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

    /// Drops what was loaded for a diff buffer that was closed, and closes its
    /// files in the backends that have them open.
    pub async fn close(&self, uri: &Url) {
        self.diffs.lock().await.remove(uri);
        let slots = self.slots.lock().unwrap().clone();
        let mut tasks = tokio::task::JoinSet::new();
        for (file_type, slot) in slots {
            let uri = uri.clone();
            tasks.spawn(async move {
                // Waiting for the write lock holds up requests on other diffs.
                match &*slot.read().await {
                    BackendState::Running(backend) if backend.has_open(&uri) => {}
                    _ => return,
                }
                if let BackendState::Running(backend) = &mut *slot.write().await {
                    if backend.has_open(&uri) {
                        backend.close_all(file_type).await;
                    }
                }
            });
        }
        while tasks.join_next().await.is_some() {}
    }

    async fn old_diff(&self, uri: &Url, diff: Arc<ParsedDiff>) -> Option<Arc<OldDiff>> {
        let mut diffs = self.diffs.lock().await;
        if let Some(loaded) = diffs.get(uri) {
            let keep = loaded.old.is_some() || loaded.at.elapsed() < BASE_RETRY_INTERVAL;
            if keep && Arc::ptr_eq(&loaded.from, &diff) {
                return loaded.old.clone();
            }
        }
        let old = tokio::time::timeout(GIT_TIMEOUT, load_old_diff(self.root(), &diff))
            .await
            .unwrap_or_else(|_| {
                warn!("Reading the old side of {} from git timed out", uri);
                None
            })
            .map(Arc::new);
        let loaded = LoadedDiff {
            from: diff,
            old: old.clone(),
            at: Instant::now(),
        };
        diffs.insert(uri.clone(), loaded);
        old
    }

    /// The backend for `file_type`, started if needed, with the files of `old`
    /// open.  They stay so while the guard is held.
    async fn synced_backend(
        &self,
        file_type: SupportedFileType,
        uri: &Url,
        old: &Arc<OldDiff>,
        config: &BackendConfig,
        editor: &EditorSupport,
    ) -> Option<OwnedRwLockReadGuard<BackendState, RunningBackend>> {
        let slot = self.slot(file_type);
        let state = slot.clone().read_owned().await;
        let synced = OwnedRwLockReadGuard::try_map(state, |state| match state {
            BackendState::Running(backend) if backend.is_ready(old) => Some(&**backend),
            _ => None,
        });
        match synced {
            Ok(backend) => return Some(backend),
            // Release the read lock before taking the write lock.
            Err(state) => drop(state),
        }

        let mut state = slot.write_owned().await;
        let crashes = match &*state {
            BackendState::NotStarted => Some(0),
            BackendState::Running(backend) if backend.client.has_exited() => {
                Some(crash_count(backend.crashes, backend.client.uptime()))
            }
            _ => None,
        };
        if let Some(crashes) = crashes {
            *state = match self.start(file_type, crashes, config, editor).await {
                Some(client) => {
                    BackendState::Running(Box::new(RunningBackend::new(client, crashes)))
                }
                None => BackendState::Failed,
            };
        }
        let BackendState::Running(backend) = &mut *state else {
            return None;
        };
        if !backend.is_ready(old) {
            backend.sync(file_type, uri, old.clone()).await;
        }
        let state = OwnedRwLockWriteGuard::downgrade(state);
        OwnedRwLockReadGuard::try_map(state, |state| match state {
            BackendState::Running(backend) => Some(&**backend),
            _ => None,
        })
        .ok()
    }

    /// Starts a backend that has crashed `crashes` times.  No notification
    /// handler is set, so its diagnostics go nowhere.
    async fn start(
        &self,
        file_type: SupportedFileType,
        crashes: u32,
        config: &BackendConfig,
        editor: &EditorSupport,
    ) -> Option<ClientForBackendServer> {
        if config.disabled {
            info!("Backend for {:?} is disabled", file_type);
            return None;
        }
        info!("Starting old-side backend for {:?}", file_type);
        let error = if crashes > MAX_RESTARTS {
            let (command, _) = config.command_line(file_type);
            format!("{} crashed {} times", command, crashes)
        } else {
            match spawn_configured_backend(file_type, self.root(), config) {
                Ok(client) => match client.initialize_for(editor).await {
                    Ok(_) => {
                        client.initialized().await;
                        return Some(client);
                    }
                    Err(e) => format!("{} failed to initialize: {}", client.lsp_command, e),
                },
                Err(failure) => format!("{} {}", failure.command, failure.reason),
            }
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
        let warmup_left = WARMUP.saturating_sub(self.backend.client.uptime());
        let give_up = Instant::now() + WARMUP_RETRY.min(warmup_left);
        loop {
            match request().await {
                Ok(Some(result)) => {
                    self.backend.warm.store(true, Ordering::Relaxed);
                    return Some(result);
                }
                Ok(None) => {}
                Err(e) => warn!("Old-side backend request failed: {:?}", e),
            }
            if self.backend.warm.load(Ordering::Relaxed)
                || self.backend.client.has_exited()
                || Instant::now() >= give_up
            {
                return None;
            }
            tokio::time::sleep(RETRY_INTERVAL).await;
        }
    }

    fn map_locations(&self, locations: Vec<Location>) -> Option<Vec<Location>> {
        let mapped = self.old.map_locations(
            self.file_type,
            locations,
            &self.diff_uri,
            self.mode,
            read_source,
        );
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
        self.definition(|| self.backend.client.goto_definition(&params))
            .await
    }

    pub async fn goto_type_definition(
        &self,
        params: GotoTypeDefinitionParams,
    ) -> Option<GotoDefinitionResponse> {
        let params = GotoTypeDefinitionParams {
            text_document_position_params: self.position.clone(),
            ..params
        };
        self.definition(|| self.backend.client.goto_type_definition(&params))
            .await
    }

    async fn definition<F>(&self, mut request: impl FnMut() -> F) -> Option<GotoDefinitionResponse>
    where
        F: Future<Output = anyhow::Result<Option<GotoDefinitionResponse>>>,
    {
        let locations = self
            .ask(|| {
                let response = request();
                async move { Ok(definition_locations(response.await?)) }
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
