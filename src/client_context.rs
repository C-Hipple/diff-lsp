//! What a session learns from its client over LSP instead of from the init
//! file: the project root, the diff text, its type, and how lines are counted.
//!
//! # Line numbers
//!
//! Every [`InputLineNumber`] in a [`ParsedDiff`] comes out of the parsers as
//! the 1-based line of the parsed text, and everything that reads one
//! (requests, diagnostics, symbols, folds, diff locations) uses it as an LSP
//! `position.line` unchanged.
//! So [`PositionsMode::apply`], run once on each parsed diff, is the only
//! place that decides which lines go over the wire.

use std::collections::HashMap;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use log::{info, warn};
use serde_json::Value;
use tower_lsp::lsp_types::{
    DidChangeTextDocumentParams, InitializeParams, TextDocumentItem, TextDocumentSyncKind,
    TextDocumentSyncOptions, Url,
};

use crate::parsers::code_review::CodeReviewDiff;
use crate::parsers::magit::MagitDiff;
use crate::parsers::utils::{buffer_type, InputLineNumber, Parsable, ParsedDiff};
use crate::project_root::ProjectRoot;

/// Reads a string-valued `initializationOptions` key.  A value `parse` doesn't
/// know is logged and treated as missing.
fn string_option<T>(
    options: Option<&Value>,
    key: &str,
    parse: impl Fn(&str) -> Option<T>,
) -> Option<T> {
    let value = options?.get(key).filter(|v| !v.is_null())?;
    let parsed = value.as_str().and_then(parse);
    if parsed.is_none() {
        warn!("Ignoring unknown value for {}: {}", key, value);
    }
    parsed
}

/// How lines of a diff buffer are counted in LSP positions, both ways.
/// Set from `initializationOptions.positions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PositionsMode {
    /// 1-based lines of the init file.
    #[default]
    Legacy,
    /// 0-based lines of the document the client opened, as LSP specifies.
    Lsp,
}

impl PositionsMode {
    pub fn from_initialization_options(options: Option<&Value>) -> Self {
        string_option(options, "positions", |s| match s {
            "legacy" => Some(PositionsMode::Legacy),
            "lsp" => Some(PositionsMode::Lsp),
            _ => None,
        })
        .unwrap_or_default()
    }

    /// Turns the lines of a freshly parsed diff (1-based) into the client's.
    pub fn apply(self, mut diff: ParsedDiff) -> ParsedDiff {
        if self == PositionsMode::Lsp {
            let to_lsp = |line: InputLineNumber| InputLineNumber(line.0.saturating_sub(1));
            let lines_map = diff.lines_map.into_iter();
            diff.lines_map = lines_map.map(|(l, mapped)| (to_lsp(l), mapped)).collect();
            let old_lines = diff.old_lines.into_iter();
            diff.old_lines = old_lines.map(|(l, old)| (to_lsp(l), old)).collect();
            for section in &mut diff.sections {
                section.start = to_lsp(section.start);
                section.end = to_lsp(section.end);
            }
        }
        diff
    }
}

/// The kind of diff buffer, for text without a `Type:` header.  Named like the
/// header's values, in a document's `languageId` or
/// `initializationOptions.diffType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffType {
    CodeReview,
    MagitStatus,
}

impl DiffType {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "code-review" | "my-code-review" => Some(DiffType::CodeReview),
            "magit-status" => Some(DiffType::MagitStatus),
            _ => None,
        }
    }

    fn parse(self, source: &str) -> Option<ParsedDiff> {
        match self {
            DiffType::CodeReview => CodeReviewDiff::parse(source),
            DiffType::MagitStatus => MagitDiff::parse(source),
        }
    }
}

/// Settings fixed by `initialize`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClientContext {
    pub positions: PositionsMode,
    pub diff_type: Option<DiffType>,
    /// Diff buffers are the text the client sends rather than the file their
    /// URI names.  Clients that write an init file prepend headers to it, so
    /// the text they send has different line numbers.
    pub client_text: bool,
}

impl ClientContext {
    pub fn new(params: &InitializeParams, startup: Startup) -> (Self, Startup) {
        let options = params.initialization_options.as_ref();
        let positions = PositionsMode::from_initialization_options(options);
        let startup = startup.for_client(positions);
        let context = ClientContext {
            positions,
            diff_type: string_option(options, "diffType", DiffType::from_name),
            client_text: positions == PositionsMode::Lsp || startup == Startup::NoInitFile,
        };
        (context, startup)
    }

    /// Parses a diff buffer, with lines numbered as this client counts them.
    /// The text's own `Type:` header wins over `language_id`, and that over
    /// the `diffType` option.
    pub fn parse(&self, source: &str, language_id: Option<&str>) -> Option<ParsedDiff> {
        let diff_type = language_id
            .and_then(DiffType::from_name)
            .or(self.diff_type)
            .filter(|_| buffer_type(source).is_none());
        let diff = match diff_type {
            Some(diff_type) => diff_type.parse(source),
            None => ParsedDiff::parse(source),
        }?;
        Some(self.positions.apply(diff))
    }

    /// Changes are only of use when the text they carry is.
    pub fn sync_options(&self) -> TextDocumentSyncOptions {
        TextDocumentSyncOptions {
            open_close: Some(true),
            change: Some(if self.client_text {
                TextDocumentSyncKind::FULL
            } else {
                TextDocumentSyncKind::NONE
            }),
            ..Default::default()
        }
    }
}

/// Where the startup settings (root, languages, fetch) came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Startup {
    /// An init file the client named.
    #[default]
    Explicit,
    /// The newest init file in the temp dir, which may be another client's.
    Scanned,
    /// No init file: the client provides everything.
    NoInitFile,
}

impl Startup {
    /// Drops a scanned init file for clients using `"positions": "lsp"`: none
    /// of those write one without naming it.
    fn for_client(self, positions: PositionsMode) -> Startup {
        if self == Startup::Scanned && positions == PositionsMode::Lsp {
            info!("Ignoring the init file found in the temp dir; using the client's root");
            return Startup::NoInitFile;
        }
        self
    }
}

/// The session's [`ProjectRoot`]: fixed at startup when it comes from an init
/// file, or by `initialize` when it comes from the client.
#[derive(Debug)]
pub struct SessionRoot {
    startup: ProjectRoot,
    client: OnceLock<ProjectRoot>,
}

impl SessionRoot {
    pub fn new(startup: &str) -> Self {
        SessionRoot {
            startup: ProjectRoot::new(startup),
            client: OnceLock::new(),
        }
    }

    /// Replaces the startup root.  Only the first call has an effect.
    pub fn set_from_client(&self, root: &str) {
        if self.client.set(ProjectRoot::new(root)).is_err() {
            warn!("The project root is already set");
        }
    }
}

impl Deref for SessionRoot {
    type Target = ProjectRoot;

    fn deref(&self) -> &ProjectRoot {
        self.client.get().unwrap_or(&self.startup)
    }
}

/// The root folder a client names in `initialize`: `rootUri`, else the first
/// workspace folder, else `rootPath`, else the directory diff-lsp runs in.
#[allow(deprecated)] // InitializeParams::root_path
pub fn client_root(params: &InitializeParams) -> String {
    let folders = params.workspace_folders.iter().flatten().map(|f| &f.uri);
    let path = params
        .root_uri
        .iter()
        .chain(folders)
        .find_map(|uri| uri.to_file_path().ok())
        .or_else(|| params.root_path.as_ref().map(PathBuf::from))
        .unwrap_or_else(|| {
            warn!("The client named no root folder; using the current directory");
            std::env::current_dir().unwrap_or_default()
        });
    let path = path.to_string_lossy();
    match path.trim_end_matches('/') {
        "" => path.into_owned(),
        trimmed => trimmed.to_string(),
    }
}

/// The documents the client has open, as it last sent them.
#[derive(Debug, Default)]
pub struct ClientDocuments {
    documents: Mutex<HashMap<Url, TextDocumentItem>>,
}

impl ClientDocuments {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Url, TextDocumentItem>> {
        self.documents.lock().unwrap()
    }

    pub fn open(&self, document: &TextDocumentItem) {
        self.lock().insert(document.uri.clone(), document.clone());
    }

    pub fn close(&self, uri: &Url) {
        self.lock().remove(uri);
    }

    pub fn get(&self, uri: &Url) -> Option<TextDocumentItem> {
        self.lock().get(uri).cloned()
    }

    /// Applies a full-text change.  Returns false if there's nothing to apply:
    /// the document isn't open, a newer version has already been seen (handlers
    /// run concurrently), or the change is a partial one.
    pub fn change(&self, params: DidChangeTextDocumentParams) -> bool {
        let mut documents = self.lock();
        let Some(document) = documents.get_mut(&params.text_document.uri) else {
            warn!("Change to {} which isn't open", params.text_document.uri);
            return false;
        };
        if params.text_document.version < document.version {
            return false;
        }
        if params.content_changes.iter().any(|c| c.range.is_some()) {
            warn!("Ignoring a partial change; only full-text sync is supported");
            return false;
        }
        let Some(change) = params.content_changes.into_iter().next_back() else {
            return false;
        };
        document.text = change.text;
        document.version = params.text_document.version;
        true
    }
}
