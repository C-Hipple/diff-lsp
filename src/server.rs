use std::fs::read_to_string;
use strum::IntoEnumIterator;

use expanduser::expanduser;
use log::{debug, info, trace, warn};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use itertools::Itertools;
use serde_json::Value;
use tower_lsp::jsonrpc::{Error as LspError, Result as LspResult};
use tower_lsp::lsp_types::request::{
    GotoImplementationParams, GotoImplementationResponse, GotoTypeDefinitionParams,
    GotoTypeDefinitionResponse,
};
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer};

use anyhow::{anyhow, Result};

use std::sync::{Arc, LazyLock, OnceLock};
use tokio::sync::{Mutex, RwLock};

use crate::backend_config::{split_args, BackendConfig, BackendConfigs};
use crate::backend_events::{labelled_sender, start_forwarder, BackendEvent, EditorSupport};
use crate::call_hierarchy::{tag_item, untag_item};
use crate::checkout;
use crate::client;
use crate::client_context::{client_root, ClientContext, ClientDocuments, SessionRoot, Startup};
use crate::diagnostics::{
    map_diagnostics_for_diff, publish_diagnostics_from_notification, DiagnosticsMode,
    DiagnosticsStore,
};
use crate::folding;
use crate::hover::map_hover_range;
use crate::lifecycle::BackendExits;
use crate::old_side::{OldSide, OldSideQuery, RemovedLinesMode};
use crate::parsers::file_header::{diff_git_filename, status_filename};
use crate::reverse_map::{DiffLocationMapper, DiffLocationsMode, ReverseIndex};
use crate::symbols;
use crate::utils::{fetch_on_startup, fetch_origin_nonblocking, get_unique_elements};
use crate::workspace_symbols::merge_workspace_symbols;

use crate::SupportedFileType;
use crate::*;

/// Commands handled by `workspace/executeCommand`.
pub const SUPPORTED_COMMANDS: &[&str] = &["refresh", "fetch", "check"];

pub type BackendHandle = Arc<client::ClientForBackendServer>;
pub type BackendsMap = HashMap<SupportedFileType, BackendHandle>;

/// A backend LSP that could not be started (or initialized).  diff-lsp keeps
/// running without it; the user is told via `window/showMessage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendFailure {
    pub file_type: SupportedFileType,
    pub command: String,
    pub reason: String,
}

impl BackendFailure {
    pub fn user_message(&self) -> String {
        format!(
            "{} {}; {:?} features disabled",
            self.command, self.reason, self.file_type
        )
    }
}

/// Spawns one backend process.  Does not send `initialize`.
pub fn spawn_backend(
    file_type: SupportedFileType,
    dir: &str,
    command_override: Option<(String, Option<String>)>,
) -> std::result::Result<client::ClientForBackendServer, BackendFailure> {
    let mut config = BackendConfig::default();
    if let Some((command, args)) = command_override {
        config.command = Some(command);
        config.args = Some(split_args(args));
    }
    spawn_configured_backend(file_type, dir, &config)
}

/// Like [`spawn_backend`], with the user's configuration for the language.
pub fn spawn_configured_backend(
    file_type: SupportedFileType,
    dir: &str,
    config: &BackendConfig,
) -> std::result::Result<client::ClientForBackendServer, BackendFailure> {
    let (command, args) = config.command_line(file_type);
    info!("Starting client for server: {:?} in dir {:?}", command, dir);
    client::ClientForBackendServer::spawn(command.clone(), &args, dir)
        .map(|backend| {
            backend.with_configuration(
                config.initialization_options_for(file_type),
                config.settings.clone(),
            )
        })
        .map_err(|e| {
            warn!("Failed to start {} for {:?}: {:?}", command, file_type, e);
            BackendFailure {
                file_type,
                command,
                reason: e.to_string(),
            }
        })
}

/// Spawns a backend for each of `active_langs`.  A backend that fails to spawn
/// (e.g. the binary isn't installed) is skipped and returned in the failure
/// list instead of aborting the whole server.
pub fn create_backends_map(
    active_langs: Vec<SupportedFileType>,
    dir: &str,
) -> (BackendsMap, Vec<BackendFailure>) {
    let mut backends: BackendsMap = HashMap::new();
    let mut failures = vec![];

    for supported_lang in SupportedFileType::iter() {
        if active_langs.contains(&supported_lang) {
            match spawn_backend(supported_lang, dir, None) {
                Ok(backend) => {
                    backends.insert(supported_lang, Arc::new(backend));
                }
                Err(failure) => failures.push(failure),
            }
        }
    }
    (backends, failures)
}

static ROOT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^Root:\s+(.*)").unwrap());
static WORKTREE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^Worktree:\s+(.*)").unwrap());
static FILE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(modified|new file|deleted|renamed)\s+(.*)").unwrap());
static DIFF_GIT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^diff --git\s+(.*)").unwrap());

pub fn read_initialization_params_from_tempfile(
    file_path: &PathBuf,
) -> Result<(String, Option<String>, Vec<SupportedFileType>)> {
    if let Ok(input) = read_to_string(file_path) {
        let mut cwd = String::new();
        let mut worktree: Option<String> = None;
        let mut file_types: Vec<SupportedFileType> = vec![];
        // Values may be padded with extra whitespace (the emacs client
        // tab-aligns header values), so match any run of whitespace and trim.

        for line in input.lines() {
            if let Some(caps) = ROOT_RE.captures(line) {
                cwd = caps.get(1).unwrap().as_str().trim().to_string();
                // break;
            }
            if let Some(caps) = WORKTREE_RE.captures(line) {
                let value = caps.get(1).unwrap().as_str().trim();
                // Clients may emit the header with no value (or a serialized
                // JS null) when no worktree exists for the review.
                if !value.is_empty() && value != "undefined" && value != "null" {
                    worktree = Some(value.to_string());
                }
            }
            if let Some(caps) = FILE_RE.captures(line) {
                trace!("caps: {:?}", caps.len());
                let filename = status_filename(&caps[1], &caps[2]);
                if let Some(file_type) = SupportedFileType::from_filename(filename) {
                    file_types.push(file_type);
                }
            } else if let Some(caps) = DIFF_GIT_RE.captures(line) {
                if let Some(file_type) =
                    SupportedFileType::from_filename(diff_git_filename(&caps[1]))
                {
                    file_types.push(file_type);
                }
            }
        }
        let expanded_cwd = expanduser(cwd)?
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow!("Failed to convert path to string"))?;
        Ok((expanded_cwd, worktree, get_unique_elements(&file_types)))
    } else {
        Err(anyhow!("Unable to read input tempfile"))
    }
}

#[derive(Debug)]
pub struct DiffLsp {
    pub client: Client,
    /// Running, initialized backends.  Clone the `Arc` out under a read lock;
    /// don't hold the map lock across backend I/O.
    pub backends: Arc<RwLock<BackendsMap>>,
    /// File types whose backend failed to start or kept crashing; not retried on every didOpen.
    failed_backends: Arc<Mutex<HashSet<SupportedFileType>>>,
    /// Reports backends that exit and remembers which ones to restart.
    exits: BackendExits,
    /// Failures from before the client was ready; shown in `initialized`.
    pending_failures: Mutex<Vec<BackendFailure>>,
    /// Shown in `initialized`, like `pending_failures`.
    startup_warning: Mutex<Option<String>>,
    /// Diff buffers the user has been told don't match the checkout, since
    /// they were last read.
    checkout_warned: Mutex<HashSet<Url>>,
    /// Serializes lazy backend startup so a language is only spawned once.
    startup_lock: Mutex<()>,
    /// Test hook: spawn this command instead of the real backend for lazy startups.
    command_override: Option<(String, Option<String>)>,
    /// Repo to `git fetch` in `initialize`, unless `fetchOnStartup` is false.
    startup_fetch_repo: Option<String>,
    /// Languages whose backend is started in `initialize`, once its configuration is known.
    startup_langs: Vec<SupportedFileType>,
    /// Set from `initializationOptions.backends`.
    backend_configs: std::sync::RwLock<BackendConfigs>,
    pub diff_map: Arc<Mutex<HashMap<Url, Arc<ParsedDiff>>>>,
    /// The project root, and its symlink-free form that the backends use.
    project_root: Arc<SessionRoot>,
    startup: Startup,
    /// Set in `initialize`; see `client_context`.
    context: OnceLock<ClientContext>,
    /// The diff buffers as the client last sent them.
    documents: ClientDocuments,
    /// How backend locations are mapped back into the diff buffer (initializationOptions.diffLocations).
    pub diff_locations_mode: std::sync::Mutex<DiffLocationsMode>,
    /// Latest backend diagnostics per source file.
    pub diagnostics: Arc<Mutex<DiagnosticsStore>>,
    /// Which diff lines get diagnostics; set from `initializationOptions.diagnostics`.
    pub diagnostics_mode: Arc<std::sync::RwLock<DiagnosticsMode>>,
    /// What the editor declared in `initialize`; passed on to every backend.
    editor_support: std::sync::RwLock<EditorSupport>,
    /// Every backend forwards its notifications here (see `labelled_sender`).
    notification_tx: tokio::sync::mpsc::UnboundedSender<BackendEvent>,
    /// Taken in `initialized`, when the diagnostics task starts.
    notification_rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<BackendEvent>>>,
    /// Answers requests on removed lines (initializationOptions.removedLines).
    pub old_side: Arc<OldSide>,
}

/// Maps the stored backend diagnostics onto each diff buffer (all of them, or
/// just `only_uri`) and publishes them to the editor.  Empty sets are sent too,
/// so fixed problems disappear.
async fn publish_diff_diagnostics(
    client: &Client,
    diff_map: &Mutex<HashMap<Url, Arc<ParsedDiff>>>,
    store: &Mutex<DiagnosticsStore>,
    mode: DiagnosticsMode,
    root: &str,
    only_uri: Option<&Url>,
) {
    if mode == DiagnosticsMode::Off {
        return;
    }
    let diffs: Vec<(Url, Arc<ParsedDiff>)> = {
        let diff_map = diff_map.lock().await;
        diff_map
            .iter()
            .filter(|(uri, _)| only_uri.is_none_or(|only| only == *uri))
            .map(|(uri, diff)| (uri.clone(), Arc::clone(diff)))
            .collect()
    };
    let mut to_publish: Vec<(Url, Vec<Diagnostic>)> = vec![];
    for (uri, diff) in diffs {
        let with_diagnostics: HashSet<String> = {
            let store = store.lock().await;
            diff.filenames
                .iter()
                .filter(|f| {
                    uri_from_relative_filename(root.to_string(), f)
                        .is_some_and(|uri| store.get(&uri).is_some())
                })
                .cloned()
                .collect()
        };
        let diff = checkout::keep_matching_lines(&diff, root, |f| with_diagnostics.contains(f));
        let diags = map_diagnostics_for_diff(&diff, root, &*store.lock().await, mode);
        to_publish.push((uri, diags));
    }
    for (uri, diags) in to_publish {
        info!("Publishing {} diagnostics to {}", diags.len(), uri);
        client.publish_diagnostics(uri, diags, None).await;
    }
}

impl DiffLsp {
    pub fn new(client: Client, backends: BackendsMap, root: String) -> Self {
        let (notification_tx, notification_rx) = tokio::sync::mpsc::unbounded_channel();
        for backend in backends.values() {
            let tx = labelled_sender(&backend.lsp_command, notification_tx.clone());
            backend.set_notification_handler(tx);
        }
        let backends = Arc::new(RwLock::new(backends));
        let failed_backends = Arc::new(Mutex::new(HashSet::new()));
        let project_root = Arc::new(SessionRoot::new(&root));
        let old_side = Arc::new(OldSide::new(client.clone(), project_root.clone()));
        let server = DiffLsp {
            exits: BackendExits::new(client.clone(), backends.clone(), failed_backends.clone()),
            client,
            backends,
            failed_backends,
            pending_failures: Mutex::new(vec![]),
            startup_warning: Mutex::new(None),
            checkout_warned: Mutex::new(HashSet::new()),
            startup_lock: Mutex::new(()),
            command_override: None,
            startup_fetch_repo: None,
            startup_langs: vec![],
            backend_configs: std::sync::RwLock::new(BackendConfigs::default()),
            diff_map: Arc::new(Mutex::new(HashMap::new())),
            project_root,
            startup: Startup::default(),
            context: OnceLock::new(),
            documents: ClientDocuments::default(),
            diff_locations_mode: std::sync::Mutex::new(DiffLocationsMode::default()),
            diagnostics: Arc::new(Mutex::new(DiagnosticsStore::new())),
            diagnostics_mode: Arc::new(std::sync::RwLock::new(DiagnosticsMode::default())),
            editor_support: std::sync::RwLock::new(EditorSupport::default()),
            notification_tx,
            notification_rx: Mutex::new(Some(notification_rx)),
            old_side,
        };
        info!("Starting server: {:?}", server);
        server
    }

    /// Starts the backends for `langs` during `initialize`.  Failures are
    /// reported once the client is initialized and are not retried.
    pub fn with_startup_languages(mut self, langs: Vec<SupportedFileType>) -> Self {
        self.startup_langs = langs;
        self
    }

    /// Runs `git fetch origin` in `repo_path` during `initialize`, where the
    /// editor's `fetchOnStartup` option is first known.
    pub fn with_startup_fetch(mut self, repo_path: String) -> Self {
        self.startup_fetch_repo = Some(repo_path);
        self
    }

    /// A warning to show the user once the client is initialized.
    pub fn with_startup_warning(mut self, warning: Option<String>) -> Self {
        self.startup_warning = Mutex::new(warning);
        self
    }

    /// Where the root and the other startup settings came from.  They are
    /// dropped in `initialize` if the client turns out to provide them itself.
    pub fn with_startup(mut self, startup: Startup) -> Self {
        self.startup = startup;
        self
    }

    /// Test hook: use `command` (with optional args) for every backend we start.
    pub fn with_command_override(mut self, command: String, args: Option<String>) -> Self {
        self.command_override = Some((command, args));
        self
    }

    /// Returns true if the backend for this file type has failed and is disabled.
    pub async fn backend_failed(&self, file_type: SupportedFileType) -> bool {
        self.failed_backends.lock().await.contains(&file_type)
    }

    fn backend_config(&self, file_type: SupportedFileType) -> BackendConfig {
        let mut config = self
            .backend_configs
            .read()
            .map(|configs| configs.get(file_type))
            .unwrap_or_default();
        if let Some((command, args)) = self.command_override.clone() {
            config.command = Some(command);
            config.args = Some(split_args(args));
        }
        config
    }

    /// Remembers a failure from before the client is ready for showMessage;
    /// `initialized` reports it.
    async fn defer_failure(&self, failure: BackendFailure) {
        self.failed_backends.lock().await.insert(failure.file_type);
        self.pending_failures.lock().await.push(failure);
    }

    /// Spawns the backends for the startup languages, without initializing them.
    async fn spawn_startup_backends(&self) {
        for file_type in self.startup_langs.iter().copied().unique() {
            let config = self.backend_config(file_type);
            if config.disabled {
                info!("Backend for {:?} is disabled", file_type);
                continue;
            }
            if self.get_backend(file_type).await.is_some() {
                continue;
            }
            match spawn_configured_backend(file_type, self.root(), &config) {
                Ok(backend) => {
                    backend.set_notification_handler(labelled_sender(
                        &backend.lsp_command,
                        self.notification_tx.clone(),
                    ));
                    self.backends
                        .write()
                        .await
                        .insert(file_type, Arc::new(backend));
                }
                Err(failure) => self.defer_failure(failure).await,
            }
        }
    }

    async fn get_backend(&self, file_type: SupportedFileType) -> Option<BackendHandle> {
        let backend = self.backends.read().await.get(&file_type).cloned()?;
        if backend.has_exited() {
            self.exits.handle_exit(file_type).await;
            return None;
        }
        Some(backend)
    }

    /// The running backend for `file_type`, restarted first if it crashed.
    async fn get_or_restart_backend(&self, file_type: SupportedFileType) -> Option<BackendHandle> {
        if let Some(backend) = self.get_backend(file_type).await {
            return Some(backend);
        }
        if self.exits.has_crashed(file_type) {
            return self.ensure_backend(file_type).await;
        }
        None
    }

    async fn all_backends(&self) -> Vec<(SupportedFileType, BackendHandle)> {
        self.backends
            .read()
            .await
            .iter()
            .map(|(ft, b)| (*ft, b.clone()))
            .collect()
    }

    async fn report_failure(&self, failure: BackendFailure) {
        warn!("Backend disabled: {}", failure.user_message());
        self.failed_backends.lock().await.insert(failure.file_type);
        self.client
            .show_message(MessageType::WARNING, failure.user_message())
            .await;
    }

    /// Returns the running backend for `file_type`, spawning and initializing
    /// it first if needed.  Failures are remembered so a missing binary is
    /// only attempted (and reported) once per session.
    async fn ensure_backend(&self, file_type: SupportedFileType) -> Option<BackendHandle> {
        if let Some(backend) = self.get_backend(file_type).await {
            return Some(backend);
        }
        if self.backend_failed(file_type).await {
            return None;
        }
        let config = self.backend_config(file_type);
        if config.disabled {
            debug!("Backend for {:?} is disabled", file_type);
            return None;
        }

        let _guard = self.startup_lock.lock().await;
        // Re-check: another task may have started it while we waited.
        if let Some(backend) = self.get_backend(file_type).await {
            return Some(backend);
        }
        if self.backend_failed(file_type).await {
            return None;
        }

        info!("Lazily starting backend for {:?}", file_type);
        let backend = match spawn_configured_backend(file_type, self.root(), &config) {
            Ok(b) => b,
            Err(failure) => {
                self.report_failure(failure).await;
                return None;
            }
        };
        backend.set_notification_handler(labelled_sender(
            &backend.lsp_command,
            self.notification_tx.clone(),
        ));
        if let Err(e) = backend.initialize_for(&self.editor_support()).await {
            warn!(
                "Backend {} failed to initialize: {:?}",
                backend.lsp_command, e
            );
            self.report_failure(BackendFailure {
                file_type,
                command: backend.lsp_command.clone(),
                reason: "failed to initialize".to_string(),
            })
            .await;
            return None;
        }
        backend.initialized().await;

        let handle = Arc::new(backend);
        // A restarted one is told about the diffs that were already open.
        handle
            .sync_documents(file_type, self.source_files(file_type))
            .await;
        self.backends
            .write()
            .await
            .insert(file_type, handle.clone());
        self.exits.watch(file_type, &handle);
        Some(handle)
    }

    fn root(&self) -> &str {
        self.project_root.given()
    }

    fn context(&self) -> ClientContext {
        self.context.get().copied().unwrap_or_default()
    }

    async fn get_diff(&self, uri: &Url) -> Option<Arc<ParsedDiff>> {
        let map = self.diff_map.lock().await;
        map.get(uri).cloned()
    }

    async fn get_source_map(&self, text_params: &TextDocumentPositionParams) -> Option<SourceMap> {
        self.line_to_source_map(&text_params.text_document.uri, text_params.position.line)
            .await
    }

    async fn line_to_source_map(&self, uri: &Url, line_num: u32) -> Option<SourceMap> {
        if let Some(diff) = self.get_diff(uri).await {
            // info!("Found the diff at URI: {:?}", uri.clone());
            debug!(
                "Using diff with {} mapped lines, {} total lines, parsed at {:?}",
                diff.lines_map.len(),
                diff.total_lines,
                diff.parsed_at
            );
            return diff.map_diff_line_to_src(line_num);
        }
        info!("Failed to find diff at URI: {:?}", uri);
        None
    }

    /// Translates a position in a diff buffer into the matching request for
    /// the backend: finds the source line, skips lines that aren't in the new
    /// file (removed lines), finds the running backend, and rewrites the URI
    /// and position.  `None` when there's nothing to ask a backend about.
    async fn map_position(
        &self,
        params: &TextDocumentPositionParams,
    ) -> Option<(BackendHandle, TextDocumentPositionParams, SourceMap)> {
        let Some(source_map) = self.get_source_map(params).await else {
            // Headers, comments, blank lines etc. have nothing to look up.
            debug!("No source map for {:?}", params.position);
            return None;
        };
        trace!(
            "source map: {:?} - {:?}",
            source_map.source_line,
            source_map.source_line_text
        );
        if source_map.source_line_type == LineType::Removed {
            debug!("Position is on a removed line; nothing to query");
            return None;
        }
        let Some(backend) = self.get_or_restart_backend(source_map.file_type).await else {
            info!("No running backend for {:?}", source_map.file_type);
            return None;
        };
        let uri = self.project_root.backend_uri(&source_map.file_name)?;
        if !checkout::line_matches(self.root(), &source_map) {
            self.warn_checkout_mismatch(&params.text_document.uri, &source_map.file_name)
                .await;
            return None;
        }
        let diff_uri = &params.text_document.uri;
        if self.checkout_warned.lock().await.contains(diff_uri) {
            // The right commit may have been checked out since; the backends
            // still have the text from before.
            self.sync_documents().await;
        }
        let mapped = TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri },
            // The source map's lines are 1-indexed; the client's column
            // counts the diff line's +/- marker.
            position: source_map.source_position(params.position),
        };
        Some((backend, mapped, source_map))
    }

    /// Tells the user the checkout isn't the diff's, once per diff buffer
    /// until it is read again.
    async fn warn_checkout_mismatch(&self, diff_uri: &Url, filename: &str) {
        let message = checkout::mismatch_message(self.root(), filename);
        info!("{}", message);
        if self.checkout_warned.lock().await.insert(diff_uri.clone()) {
            self.client
                .show_message(MessageType::WARNING, message)
                .await;
        }
    }

    /// The running backend a call hierarchy item came from, and the item as
    /// that backend sent it.
    async fn call_hierarchy_backend(
        &self,
        item: CallHierarchyItem,
    ) -> Option<(SupportedFileType, BackendHandle, CallHierarchyItem)> {
        let (file_type, mut item) = untag_item(item)?;
        item.uri = self.project_root.to_backend_uri(item.uri);
        let Some(backend) = self.get_or_restart_backend(file_type).await else {
            info!("No running backend for {:?}", file_type);
            return None;
        };
        Some((file_type, backend, item))
    }

    /// A backend's call hierarchy item as the editor gets it.
    fn editor_item(
        &self,
        mut item: CallHierarchyItem,
        file_type: SupportedFileType,
    ) -> CallHierarchyItem {
        item.uri = self.project_root.editor_uri(item.uri);
        tag_item(item, file_type)
    }

    /// The old-side query for a position on a removed line; `None` for any
    /// other line, or when it can't be answered.
    async fn old_side_query(&self, params: &TextDocumentPositionParams) -> Option<OldSideQuery> {
        if self.old_side.mode() == RemovedLinesMode::Off {
            return None;
        }
        let diff = self.get_diff(&params.text_document.uri).await?;
        self.old_side
            .query(
                diff,
                params,
                self.diff_locations_mode(),
                |file_type| self.backend_config(file_type),
                self.editor_support(),
            )
            .await
    }

    fn diff_locations_mode(&self) -> DiffLocationsMode {
        *self.diff_locations_mode.lock().unwrap()
    }

    /// Add diff-buffer locations to backend locations (see `reverse_map`).
    async fn map_locations_to_diff(
        &self,
        diff_uri: &Url,
        locs: Option<Vec<Location>>,
    ) -> Option<Vec<Location>> {
        let locs = self.project_root.editor_locations(locs?);
        let mode = self.diff_locations_mode();
        let Some(diff) = self.get_diff(diff_uri).await else {
            return Some(locs);
        };
        let diff = checkout::keep_matching_lines(&diff, self.root(), |_| true);
        let index = ReverseIndex::from_diff(&diff);
        let mapper = DiffLocationMapper {
            index: &index,
            root: self.root(),
            diff_uri,
        };
        Some(mapper.map_locations(locs, mode))
    }

    /// Add diff-buffer locations to a goto-(type-)definition response.
    async fn map_definition_to_diff(
        &self,
        diff_uri: &Url,
        resp: Option<GotoDefinitionResponse>,
    ) -> Option<GotoDefinitionResponse> {
        let resp = self.project_root.editor_definition(resp?);
        let mode = self.diff_locations_mode();
        let Some(diff) = self.get_diff(diff_uri).await else {
            return Some(resp);
        };
        let diff = checkout::keep_matching_lines(&diff, self.root(), |_| true);
        let index = ReverseIndex::from_diff(&diff);
        let mapper = DiffLocationMapper {
            index: &index,
            root: self.root(),
            diff_uri,
        };
        Some(mapper.map_definition_response(resp, mode))
    }

    fn editor_support(&self) -> EditorSupport {
        self.editor_support
            .read()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    fn diagnostics_mode(&self) -> DiagnosticsMode {
        self.diagnostics_mode.read().map(|m| *m).unwrap_or_default()
    }

    /// Publishes mapped diagnostics for one diff buffer (e.g. after it is
    /// opened or re-parsed).
    async fn publish_diagnostics_for(&self, uri: &Url) {
        publish_diff_diagnostics(
            &self.client,
            &self.diff_map,
            &self.diagnostics,
            self.diagnostics_mode(),
            self.root(),
            Some(uri),
        )
        .await;
    }

    /// Starts the task that stores `publishDiagnostics` from the backends and
    /// republishes the diff buffers whenever they change.  Everything else goes
    /// to the progress/message forwarder.  Runs once.
    async fn start_diagnostics_task(&self) {
        let Some(mut rx) = self.notification_rx.lock().await.take() else {
            return;
        };
        let client = self.client.clone();
        let diff_map = self.diff_map.clone();
        let store = self.diagnostics.clone();
        let mode = self.diagnostics_mode.clone();
        let project_root = self.project_root.clone();
        let forward_tx = start_forwarder(self.client.clone(), &self.editor_support());
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                let diagnostics = event
                    .notification
                    .as_ref()
                    .and_then(publish_diagnostics_from_notification);
                let Some(params) = diagnostics else {
                    let _ = forward_tx.send(event);
                    continue;
                };
                let params = project_root.editor_diagnostics(params);
                debug!(
                    "Backend published {} diagnostics for {}",
                    params.diagnostics.len(),
                    params.uri
                );
                if !store.lock().await.update(params) {
                    continue;
                }
                let mode = mode.read().map(|m| *m).unwrap_or_default();
                publish_diff_diagnostics(
                    &client,
                    &diff_map,
                    &store,
                    mode,
                    project_root.given(),
                    None,
                )
                .await;
            }
        });
    }

    /// The source files of one type in any of the open diff buffers.
    async fn source_files(&self, file_type: SupportedFileType) -> Vec<Url> {
        let diffs: Vec<_> = self.diff_map.lock().await.values().cloned().collect();
        diffs
            .iter()
            .flat_map(|diff| &diff.filenames)
            .unique()
            .filter(|f| SupportedFileType::from_filename(f.to_string()) == Some(file_type))
            .filter_map(|f| self.project_root.backend_uri(f))
            .collect()
    }

    /// Tells the running backends about source files that were added to or
    /// dropped from the open diff buffers, or changed on disk.
    async fn sync_documents(&self) {
        for (file_type, backend) in self.all_backends().await {
            backend
                .sync_documents(file_type, self.source_files(file_type))
                .await;
        }
    }

    /// `sync_documents`, then starts the backends `diffs` need that aren't
    /// running yet; those can be slow, so the running ones go first.
    async fn sync_and_start_backends(&self, diffs: &[Arc<ParsedDiff>]) {
        self.sync_documents().await;
        let file_types: Vec<_> = diffs
            .iter()
            .flat_map(|diff| &diff.filenames)
            .filter_map(|f| SupportedFileType::from_filename(f.clone()))
            .unique()
            .collect();
        for file_type in file_types {
            if self.get_backend(file_type).await.is_some() {
                continue;
            }
            if let Some(backend) = self.ensure_backend(file_type).await {
                backend
                    .sync_documents(file_type, self.source_files(file_type))
                    .await;
            }
        }
    }

    /// Re-reads and parses a diff buffer.  With `only_if_open`, a buffer that
    /// was closed in the meantime stays closed.
    async fn refresh_file(&self, uri: &Url, only_if_open: bool) -> Option<Arc<ParsedDiff>> {
        let context = self.context();
        if context.client_text {
            return self.refresh_from_client_text(uri).await;
        }
        let document = self.documents.get(uri);
        let real_path = uri
            .to_file_path()
            .unwrap_or_else(|_| PathBuf::from(uri.path()));
        debug!("Calling refresh_file for the real path: {:?}", real_path);

        let contents = match fs::read_to_string(&real_path) {
            Ok(contents) => contents,
            Err(e) => {
                warn!("Unable to read diff buffer file {:?}: {}", real_path, e);
                return None;
            }
        };
        let language_id = document.as_ref().map(|d| d.language_id.as_str());
        if let Some(diff) = context.parse(&contents, language_id) {
            let diff = Arc::new(diff);
            self.checkout_warned.lock().await.remove(uri);
            let mut diff_map = self.diff_map.lock().await;

            if let Some(diff_before) = diff_map.get(uri) {
                debug!("Diff before len: {:?}", diff_before.lines_map.len());
            } else if only_if_open {
                return None;
            }
            debug!("Diff new len: {:?}", diff.lines_map.len());

            diff_map.insert(uri.clone(), Arc::clone(&diff)); // Use the *same* lock to insert
            Some(diff)
        } else {
            None
        }
    }

    /// Parses the text the client last sent.  A buffer that is closed or no
    /// longer a diff loses its mapping and its diagnostics.
    async fn refresh_from_client_text(&self, uri: &Url) -> Option<Arc<ParsedDiff>> {
        let mut diff_map = self.diff_map.lock().await;
        // Read under the lock: handlers run concurrently, and an older text
        // must not replace a newer one.
        let diff = self
            .documents
            .get(uri)
            .and_then(|d| self.context().parse(&d.text, Some(&d.language_id)))
            .map(Arc::new);
        if let Some(diff) = diff {
            diff_map.insert(uri.clone(), Arc::clone(&diff));
            drop(diff_map);
            self.checkout_warned.lock().await.remove(uri);
            return Some(diff);
        }
        let had_diff = diff_map.remove(uri).is_some();
        drop(diff_map);
        if had_diff {
            self.clear_diagnostics(uri).await;
        }
        None
    }

    async fn clear_diagnostics(&self, uri: &Url) {
        if self.diagnostics_mode() != DiagnosticsMode::Off {
            self.client
                .publish_diagnostics(uri.clone(), vec![], None)
                .await;
        }
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for DiffLsp {
    async fn initialize(&self, params: InitializeParams) -> LspResult<InitializeResult> {
        let (context, startup) = ClientContext::new(&params, self.startup);
        info!("Client context: {:?}, {:?}", context, startup);
        let _ = self.context.set(context);
        let has_init_file = startup != Startup::NoInitFile;
        if !has_init_file {
            self.project_root.set_from_client(&client_root(&params));
            info!("Using the client's root {:?}", self.root());
            // It's about the init file's worktree.
            self.startup_warning.lock().await.take();
        }
        let mode =
            DiffLocationsMode::from_initialization_options(params.initialization_options.as_ref());
        info!("diffLocations mode: {:?}", mode);
        *self.diff_locations_mode.lock().unwrap() = mode;
        let diagnostics_mode =
            DiagnosticsMode::from_initialization_options(params.initialization_options.as_ref());
        info!("Diagnostics mode: {:?}", diagnostics_mode);
        if let Ok(mut m) = self.diagnostics_mode.write() {
            *m = diagnostics_mode;
        }
        let fetch_repo = if has_init_file {
            self.startup_fetch_repo.as_deref()
        } else {
            Some(self.root())
        };
        if let Some(repo) = fetch_repo {
            if fetch_on_startup(params.initialization_options.as_ref()) {
                // Best effort; failures are logged inside.
                let _ = fetch_origin_nonblocking(repo);
            }
        }
        let configs =
            BackendConfigs::from_initialization_options(params.initialization_options.as_ref());
        if let Ok(mut c) = self.backend_configs.write() {
            *c = configs;
        }
        let editor_support = EditorSupport::from_capabilities(&params.capabilities);
        info!("Editor support: {:?}", editor_support);
        if let Ok(mut s) = self.editor_support.write() {
            *s = editor_support.clone();
        }
        self.old_side
            .set_mode(RemovedLinesMode::from_initialization_options(
                params.initialization_options.as_ref(),
            ));
        info!("Starting initialize");
        if has_init_file {
            self.spawn_startup_backends().await;
        }
        let mut initializing = tokio::task::JoinSet::new();
        for (file_type, backend) in self.all_backends().await {
            info!(
                "Diff LSP doing initialize for backend: {:?}",
                backend.lsp_command
            );
            let editor_support = editor_support.clone();
            initializing.spawn(async move {
                let result = backend.initialize_for(&editor_support).await;
                (file_type, backend, result)
            });
        }
        while let Some(joined) = initializing.join_next().await {
            let Ok((file_type, backend, result)) = joined else {
                continue;
            };
            if let Err(e) = result {
                warn!(
                    "Backend {} failed to initialize: {}",
                    backend.lsp_command, e
                );
                self.backends.write().await.remove(&file_type);
                self.defer_failure(BackendFailure {
                    file_type,
                    command: backend.lsp_command.clone(),
                    reason: "failed to initialize".to_string(),
                })
                .await;
            }
        }

        let res = Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: "diff-lsp".to_string(),
                version: Some("0.1.0".to_string()),
            }),
            capabilities: ServerCapabilities {
                text_document_sync: Some(context.sync_options().into()),
                execute_command_provider: Some(ExecuteCommandOptions {
                    commands: SUPPORTED_COMMANDS.iter().map(|c| c.to_string()).collect(),
                    ..Default::default()
                }),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                definition_provider: Some(OneOf::Left(true)),
                references_provider: Some(OneOf::Left(true)),
                type_definition_provider: Some(TypeDefinitionProviderCapability::Simple(true)),
                document_symbol_provider: Some(OneOf::Left(true)),
                implementation_provider: Some(ImplementationProviderCapability::Simple(true)),
                call_hierarchy_provider: Some(CallHierarchyServerCapability::Simple(true)),
                workspace_symbol_provider: Some(OneOf::Left(true)),
                folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
                ..ServerCapabilities::default()
            },
        });
        info!("Finished initialize! {:?}", res.clone().unwrap());
        res
    }

    async fn initialized(&self, _: InitializedParams) {
        info!("Starting Initialized");
        self.start_diagnostics_task().await;
        let pending: Vec<BackendFailure> = self.pending_failures.lock().await.drain(..).collect();
        if let Some(warning) = self.startup_warning.lock().await.take() {
            self.client
                .show_message(MessageType::WARNING, warning)
                .await;
        }
        for failure in pending {
            warn!("Backend disabled: {}", failure.user_message());
            self.client
                .show_message(MessageType::WARNING, failure.user_message())
                .await;
        }
        for (file_type, backend) in self.all_backends().await {
            info!(
                "Diff LSP doing initialized for backend: {:?}",
                backend.lsp_command
            );
            backend.initialized().await;
            self.exits.watch(file_type, &backend);
        }
        info!("Finished all initialized");
    }

    async fn shutdown(&self) -> LspResult<()> {
        self.client
            .log_message(MessageType::INFO, "Shutting Down.  Cya next time!")
            .await;
        Ok(())
    }

    async fn execute_command(&self, params: ExecuteCommandParams) -> LspResult<Option<Value>> {
        info!("Doing command with params: {:?}", params);
        if params.command == "refresh" {
            let keys = {
                // unlocks when the reference goes out of scope
                let diff_map = self.diff_map.lock().await;
                diff_map.keys().cloned().collect::<Vec<_>>()
            };
            let mut diffs = vec![];
            for key in keys {
                info!("Starting refresh of {:?}", key);
                diffs.extend(self.refresh_file(&key, true).await);
                self.publish_diagnostics_for(&key).await;
                info!("Finished refresh of {:?}", key);
            }
            self.sync_and_start_backends(&diffs).await;
            fetch_origin_nonblocking(self.root());
            Ok(None)
        } else if params.command == "fetch" {
            if let Some(mut child) = fetch_origin_nonblocking(self.root()) {
                let _ = child.wait().await;
            }
            Ok(None)
        } else if params.command == "check" {
            info!("Doing check!");
            for (_, backend) in self.all_backends().await {
                backend.check_messages();
            }
            Ok(None)
        } else {
            Err(LspError::invalid_request())
        }
    }

    async fn hover(&self, params: HoverParams) -> LspResult<Option<Hover>> {
        let position = &params.text_document_position_params;
        info!(
            "Doing hover: {:?}-{:?}",
            position.position.line, position.position.character,
        );
        let (diff_uri, line) = (position.text_document.uri.clone(), position.position.line);
        if let Some(old) = self.old_side_query(position).await {
            return Ok(old.hover(params).await);
        }
        let Some((backend, mapped, source_map)) = self.map_position(position).await else {
            return Ok(None);
        };
        let mapped_params = HoverParams {
            text_document_position_params: mapped,
            work_done_progress_params: params.work_done_progress_params,
        };
        let mut hover = backend.hover(mapped_params).await.unwrap_or_else(|e| {
            warn!("Backend request failed: {:?}", e);
            None
        });
        if let Some(hover) = hover.as_mut() {
            if let (Some(range), Some(diff)) = (hover.range, self.get_diff(&diff_uri).await) {
                let diff = checkout::keep_matching_lines(&diff, self.root(), |f| {
                    f == source_map.file_name
                });
                hover.range = map_hover_range(&diff, line, &source_map, range);
            }
        }
        Ok(hover)
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        self.documents.open(&params.text_document);
        if let Some(diff) = self.refresh_file(&params.text_document.uri, false).await {
            self.sync_and_start_backends(&[diff]).await;
        }
        self.publish_diagnostics_for(&params.text_document.uri)
            .await;
        info!("Finished did_open");
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        debug!("Calling did_change {:?}", params.text_document);
        let uri = params.text_document.uri.clone();
        if !self.context().client_text || !self.documents.change(params) {
            return;
        }
        let before = self.get_diff(&uri).await;
        let after = self.refresh_file(&uri, true).await;
        let files = |diff: &Option<Arc<ParsedDiff>>| -> HashSet<String> {
            diff.iter().flat_map(|d| d.filenames.clone()).collect()
        };
        if files(&before) != files(&after) {
            self.sync_and_start_backends(after.as_slice()).await;
        }
        self.publish_diagnostics_for(&uri).await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        info!("Calling did_close {:?}", params);
        let uri = params.text_document.uri;
        self.documents.close(&uri);
        let was_open = self.diff_map.lock().await.remove(&uri).is_some();
        if was_open {
            self.clear_diagnostics(&uri).await;
        }
        self.sync_documents().await;
        // Last, as it waits for git if a base commit is being looked up.
        self.old_side.forget(&uri).await;
    }

    async fn references(&self, params: ReferenceParams) -> LspResult<Option<Vec<Location>>> {
        if let Some(old) = self.old_side_query(&params.text_document_position).await {
            let locations = old.references(params).await;
            return Ok(locations.map(|l| self.project_root.editor_locations(l)));
        }
        let diff_uri = params.text_document_position.text_document.uri.clone();
        let Some((backend, mapped, _)) = self.map_position(&params.text_document_position).await
        else {
            return Ok(None);
        };
        let mapped_params = ReferenceParams {
            text_document_position: mapped,
            ..params
        };
        match backend.references(&mapped_params).await {
            Ok(res) => Ok(self.map_locations_to_diff(&diff_uri, res).await),
            Err(e) => {
                warn!("Backend request failed: {:?}", e);
                Ok(None)
            }
        }
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> LspResult<Option<GotoDefinitionResponse>> {
        if let Some(old) = self
            .old_side_query(&params.text_document_position_params)
            .await
        {
            let response = old.goto_definition(params).await;
            return Ok(response.map(|r| self.project_root.editor_definition(r)));
        }
        let diff_uri = params
            .text_document_position_params
            .text_document
            .uri
            .clone();
        let Some((backend, mapped, _)) = self
            .map_position(&params.text_document_position_params)
            .await
        else {
            return Ok(None);
        };
        let mapped_params = GotoDefinitionParams {
            text_document_position_params: mapped,
            ..params
        };
        match backend.goto_definition(&mapped_params).await {
            Ok(res) => Ok(self.map_definition_to_diff(&diff_uri, res).await),
            Err(e) => {
                warn!("Backend request failed: {:?}", e);
                Ok(None)
            }
        }
    }

    async fn goto_type_definition(
        &self,
        params: GotoTypeDefinitionParams,
    ) -> LspResult<Option<GotoTypeDefinitionResponse>> {
        if let Some(old) = self
            .old_side_query(&params.text_document_position_params)
            .await
        {
            let response = old.goto_type_definition(params).await;
            return Ok(response.map(|r| self.project_root.editor_definition(r)));
        }
        let diff_uri = params
            .text_document_position_params
            .text_document
            .uri
            .clone();
        let Some((backend, mapped, _)) = self
            .map_position(&params.text_document_position_params)
            .await
        else {
            return Ok(None);
        };
        let mapped_params = GotoTypeDefinitionParams {
            text_document_position_params: mapped,
            ..params
        };
        match backend.goto_type_definition(&mapped_params).await {
            Ok(res) => Ok(self.map_definition_to_diff(&diff_uri, res).await),
            Err(e) => {
                warn!("Backend request failed: {:?}", e);
                Ok(None)
            }
        }
    }

    async fn goto_implementation(
        &self,
        params: GotoImplementationParams,
    ) -> LspResult<Option<GotoImplementationResponse>> {
        let diff_uri = params
            .text_document_position_params
            .text_document
            .uri
            .clone();
        let Some((backend, mapped, _)) = self
            .map_position(&params.text_document_position_params)
            .await
        else {
            return Ok(None);
        };
        let mapped_params = GotoImplementationParams {
            text_document_position_params: mapped,
            ..params
        };
        match backend.goto_implementation(&mapped_params).await {
            Ok(res) => Ok(self.map_definition_to_diff(&diff_uri, res).await),
            Err(e) => {
                warn!("Backend request failed: {:?}", e);
                Ok(None)
            }
        }
    }

    // Call hierarchy items keep their source file locations whatever
    // diffLocations says: clients send them back to ask for their calls, and
    // the ranges of those calls are positions in the same file.
    async fn prepare_call_hierarchy(
        &self,
        params: CallHierarchyPrepareParams,
    ) -> LspResult<Option<Vec<CallHierarchyItem>>> {
        let Some((backend, mapped, source_map)) = self
            .map_position(&params.text_document_position_params)
            .await
        else {
            return Ok(None);
        };
        let mapped_params = CallHierarchyPrepareParams {
            text_document_position_params: mapped,
            ..params
        };
        let items = backend
            .prepare_call_hierarchy(&mapped_params)
            .await
            .unwrap_or_else(|e| {
                warn!("Backend request failed: {:?}", e);
                None
            });
        Ok(items.map(|items| {
            items
                .into_iter()
                .map(|item| self.editor_item(item, source_map.file_type))
                .collect()
        }))
    }

    async fn incoming_calls(
        &self,
        params: CallHierarchyIncomingCallsParams,
    ) -> LspResult<Option<Vec<CallHierarchyIncomingCall>>> {
        let Some((file_type, backend, item)) = self.call_hierarchy_backend(params.item).await
        else {
            return Ok(None);
        };
        let params = CallHierarchyIncomingCallsParams { item, ..params };
        let calls = backend.incoming_calls(&params).await.unwrap_or_else(|e| {
            warn!("Backend request failed: {:?}", e);
            None
        });
        Ok(calls.map(|calls| {
            calls
                .into_iter()
                .map(|call| CallHierarchyIncomingCall {
                    from: self.editor_item(call.from, file_type),
                    from_ranges: call.from_ranges,
                })
                .collect()
        }))
    }

    async fn outgoing_calls(
        &self,
        params: CallHierarchyOutgoingCallsParams,
    ) -> LspResult<Option<Vec<CallHierarchyOutgoingCall>>> {
        let Some((file_type, backend, item)) = self.call_hierarchy_backend(params.item).await
        else {
            return Ok(None);
        };
        let params = CallHierarchyOutgoingCallsParams { item, ..params };
        let calls = backend.outgoing_calls(&params).await.unwrap_or_else(|e| {
            warn!("Backend request failed: {:?}", e);
            None
        });
        Ok(calls.map(|calls| {
            calls
                .into_iter()
                .map(|call| CallHierarchyOutgoingCall {
                    to: self.editor_item(call.to, file_type),
                    from_ranges: call.from_ranges,
                })
                .collect()
        }))
    }

    /// Asks every running backend; one that fails is left out of the result.
    async fn symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> LspResult<Option<Vec<SymbolInformation>>> {
        // Fixed order, so the result doesn't change between calls.
        let mut backends: HashMap<_, _> = self.all_backends().await.into_iter().collect();
        let requests: Vec<_> = SupportedFileType::iter()
            .filter_map(|file_type| backends.remove(&file_type))
            .map(|backend| {
                let params = params.clone();
                tokio::spawn(async move { backend.workspace_symbol(&params).await })
            })
            .collect();
        let mut results = vec![];
        for request in requests {
            match request.await {
                Ok(Ok(symbols)) => results.push(symbols.unwrap_or_default()),
                Ok(Err(e)) => warn!("Backend request failed: {:?}", e),
                Err(e) => warn!("Workspace symbol task failed: {:?}", e),
            }
        }
        let mut symbols = merge_workspace_symbols(results);
        for symbol in &mut symbols {
            symbol.location.uri = self.project_root.editor_uri(symbol.location.uri.clone());
        }
        Ok(Some(symbols))
    }

    async fn folding_range(
        &self,
        params: FoldingRangeParams,
    ) -> LspResult<Option<Vec<FoldingRange>>> {
        let diff = self.get_diff(&params.text_document.uri).await;
        Ok(diff.map(|diff| folding::folding_ranges(&diff)))
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> LspResult<Option<DocumentSymbolResponse>> {
        let diff = match self.get_diff(&params.text_document.uri).await {
            Some(diff) => diff,
            None => return Ok(None),
        };

        let diff = checkout::keep_matching_lines(&diff, self.root(), |_| true);

        // Fetch backend symbols for every file in the diff we have a backend for.
        // A failing backend just leaves that file without children.
        let mut backend_symbols: HashMap<String, DocumentSymbolResponse> = HashMap::new();
        for filename in diff.filenames.iter().unique() {
            let Some(file_type) = SupportedFileType::from_filename(filename.clone()) else {
                continue;
            };
            let Some(backend) = self.get_or_restart_backend(file_type).await else {
                continue;
            };
            let Some(uri) = self.project_root.backend_uri(filename) else {
                continue;
            };
            let mapped_params = DocumentSymbolParams {
                text_document: TextDocumentIdentifier { uri },
                work_done_progress_params: params.work_done_progress_params.clone(),
                partial_result_params: params.partial_result_params.clone(),
            };
            match backend.document_symbol(&mapped_params).await {
                Ok(Some(response)) => {
                    backend_symbols.insert(filename.clone(), response);
                }
                other => info!("No document symbols for {:?}: {:?}", filename, other),
            }
        }

        Ok(Some(DocumentSymbolResponse::Nested(
            symbols::build_diff_symbols(&diff, &backend_symbols),
        )))
    }
}
