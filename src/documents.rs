//! Which source files are open in a backend, and what it was last told about them.
//!
//! Each backend process has its own [`OpenDocuments`] (owned by
//! `ClientForBackendServer`), so a new process starts with nothing open.
//! [`OpenDocuments::reconcile`] compares it with the files the open diff
//! buffers use and returns the notifications that bring the backend up to date.

use std::collections::{HashMap, HashSet};
use std::fs;

use log::info;
use tower_lsp::lsp_types::*;

/// A `textDocument/*` notification to send to a backend.
#[derive(Debug, Clone, PartialEq)]
pub enum DocumentEvent {
    Open(DidOpenTextDocumentParams),
    Change(DidChangeTextDocumentParams),
    Save(DidSaveTextDocumentParams),
    Close(DidCloseTextDocumentParams),
}

/// The last state sent to the backend.  Kept after a close, so that a file
/// which changed in between is reported as saved when it is opened again.
#[derive(Debug)]
struct Document {
    version: i32,
    text: String,
    open: bool,
}

#[derive(Debug, Default)]
pub struct OpenDocuments {
    documents: HashMap<Url, Document>,
}

impl OpenDocuments {
    /// Makes `wanted` the set of open files, with the text `read` returns for
    /// each, and returns the notifications for the differences.  A file `read`
    /// has no text for (e.g. deleted from disk) isn't opened, or is closed.
    ///
    /// `didSave`s come last: servers start a check on each, which should see
    /// all of the changes.
    pub fn reconcile(
        &mut self,
        wanted: &[Url],
        read: impl Fn(&Url) -> Option<String>,
    ) -> Vec<DocumentEvent> {
        let mut events = vec![];
        let mut saves = vec![];
        let mut keep: HashSet<&Url> = HashSet::new();

        for uri in wanted {
            if keep.contains(uri) {
                continue;
            }
            let Some(text) = read(uri) else {
                continue;
            };
            keep.insert(uri);

            let previous = self.documents.get(uri);
            let was_open = previous.is_some_and(|d| d.open);
            let changed = previous.is_some_and(|d| d.text != text);
            if was_open && !changed {
                continue;
            }
            let version = previous.map_or(1, |d| d.version.saturating_add(1));
            events.push(if was_open {
                DocumentEvent::Change(DidChangeTextDocumentParams {
                    text_document: VersionedTextDocumentIdentifier::new(uri.clone(), version),
                    content_changes: vec![TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: text.clone(),
                    }],
                })
            } else {
                DocumentEvent::Open(DidOpenTextDocumentParams {
                    text_document: TextDocumentItem::new(
                        uri.clone(),
                        language_id(uri.path()).to_string(),
                        version,
                        text.clone(),
                    ),
                })
            });
            if changed {
                saves.push(DocumentEvent::Save(DidSaveTextDocumentParams {
                    text_document: TextDocumentIdentifier::new(uri.clone()),
                    text: None,
                }));
            }
            self.documents.insert(
                uri.clone(),
                Document {
                    version,
                    text,
                    open: true,
                },
            );
        }

        for (uri, document) in self.documents.iter_mut() {
            if document.open && !keep.contains(uri) {
                document.open = false;
                events.push(DocumentEvent::Close(DidCloseTextDocumentParams {
                    text_document: TextDocumentIdentifier::new(uri.clone()),
                }));
            }
        }
        events.extend(saves);
        events
    }

    pub fn is_open(&self, uri: &Url) -> bool {
        self.documents.get(uri).is_some_and(|d| d.open)
    }
}

/// The text of a source file; `None` if it can't be read (missing, not UTF-8).
pub fn read_source(uri: &Url) -> Option<String> {
    let path = uri.to_file_path().ok()?;
    fs::read_to_string(&path)
        .map_err(|e| info!("Not opening file {:?}: {}", path, e))
        .ok()
}

/// The LSP `languageId` of a source file, from its extension.
pub fn language_id(filename: &str) -> &'static str {
    match filename.rsplit_once('.').map_or("", |(_, ext)| ext) {
        "rs" => "rust",
        "go" => "go",
        "py" => "python",
        "ts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" | "hxx" | "hh" => "cpp",
        "java" => "java",
        "rb" => "ruby",
        "hs" | "lhs" => "haskell",
        _ => "plaintext",
    }
}
