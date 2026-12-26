// Backends are told about a source file once when a diff buffer first shows it,
// again only when its text on disk changed, and that it closed when the last
// diff buffer showing it closes.
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use diff_lsp::client::{read_message, ClientForBackendServer};
use diff_lsp::documents::{DocumentEvent, OpenDocuments};
use diff_lsp::server::{BackendHandle, DiffLsp};
use diff_lsp::SupportedFileType;
use serde_json::{json, Value};
use tokio::io::{duplex, split, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tower_lsp::lsp_types::*;
use tower_lsp::{LanguageServer, LspService, Server};

// --- OpenDocuments ---

fn uri(name: &str) -> Url {
    Url::parse(&format!("file:///repo/{}", name)).unwrap()
}

/// `reconcile` against in-memory files, with the events as short strings.
fn reconcile(docs: &mut OpenDocuments, wanted: &[&str], files: &[(&str, &str)]) -> Vec<String> {
    let wanted: Vec<Url> = wanted.iter().map(|f| uri(f)).collect();
    let files: HashMap<Url, String> = files.iter().map(|(f, t)| (uri(f), t.to_string())).collect();
    let name = |u: &Url| u.path().trim_start_matches("/repo/").to_string();
    docs.reconcile(SupportedFileType::Rust, &wanted, |u| files.get(u).cloned())
        .iter()
        .map(|event| match event {
            DocumentEvent::Open(p) => format!(
                "open {} v{} {}",
                name(&p.text_document.uri),
                p.text_document.version,
                p.text_document.text
            ),
            DocumentEvent::Change(p) => {
                assert_eq!(p.content_changes.len(), 1);
                assert_eq!(p.content_changes[0].range, None);
                format!(
                    "change {} v{} {}",
                    name(&p.text_document.uri),
                    p.text_document.version,
                    p.content_changes[0].text
                )
            }
            DocumentEvent::Save(p) => format!("save {}", name(&p.text_document.uri)),
            DocumentEvent::Close(p) => format!("close {}", name(&p.text_document.uri)),
        })
        .collect()
}

#[test]
fn test_reconcile_opens_once_and_sends_changes() {
    let mut docs = OpenDocuments::default();
    let both = ["a.rs", "b.rs"];
    assert_eq!(
        reconcile(
            &mut docs,
            &["a.rs", "b.rs", "a.rs"],
            &[("a.rs", "1"), ("b.rs", "1")]
        ),
        ["open a.rs v1 1", "open b.rs v1 1"]
    );
    assert!(reconcile(&mut docs, &both, &[("a.rs", "1"), ("b.rs", "1")]).is_empty());
    assert_eq!(
        reconcile(&mut docs, &both, &[("a.rs", "2"), ("b.rs", "1")]),
        ["change a.rs v2 2", "save a.rs"]
    );
    // Saves follow all of the changes.
    assert_eq!(
        reconcile(&mut docs, &both, &[("a.rs", "3"), ("b.rs", "2")]),
        [
            "change a.rs v3 3",
            "change b.rs v2 2",
            "save a.rs",
            "save b.rs"
        ]
    );
}

#[test]
fn test_reconcile_closes_unwanted_and_deleted_files() {
    let mut docs = OpenDocuments::default();
    reconcile(
        &mut docs,
        &["a.rs", "b.rs"],
        &[("a.rs", "1"), ("b.rs", "1")],
    );
    assert_eq!(
        reconcile(&mut docs, &["a.rs"], &[("a.rs", "1"), ("b.rs", "1")]),
        ["close b.rs"]
    );
    assert_eq!(reconcile(&mut docs, &["a.rs"], &[]), ["close a.rs"]);
    assert!(reconcile(&mut docs, &["a.rs"], &[]).is_empty());
    assert!(reconcile(&mut docs, &[], &[]).is_empty());
}

#[test]
fn test_reconcile_saves_a_file_that_changed_while_closed() {
    let mut docs = OpenDocuments::default();
    reconcile(&mut docs, &["a.rs"], &[("a.rs", "1")]);
    reconcile(&mut docs, &[], &[]);
    assert_eq!(
        reconcile(&mut docs, &["a.rs"], &[("a.rs", "1")]),
        ["open a.rs v2 1"]
    );
    reconcile(&mut docs, &[], &[]);
    assert_eq!(
        reconcile(&mut docs, &["a.rs"], &[("a.rs", "2")]),
        ["open a.rs v3 2", "save a.rs"]
    );
}

#[test]
fn test_reconcile_saves_a_file_that_joins_later() {
    let mut docs = OpenDocuments::default();
    reconcile(&mut docs, &["a.rs"], &[("a.rs", "1")]);
    let both = ["a.rs", "b.rs"];
    let files = [("a.rs", "1"), ("b.rs", "1")];
    assert_eq!(
        reconcile(&mut docs, &both, &files),
        ["open b.rs v1 1", "save b.rs"]
    );
    assert!(reconcile(&mut docs, &both, &files).is_empty());
}

// --- DiffLsp with in-memory backends ---

struct Backend {
    handle: BackendHandle,
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
}

impl Backend {
    fn new() -> Self {
        let (client_side, backend_side) = duplex(64 * 1024);
        let (cr, cw) = split(client_side);
        let (br, bw) = split(backend_side);
        Backend {
            handle: Arc::new(ClientForBackendServer::from_streams(
                "fake".to_string(),
                cr,
                cw,
            )),
            reader: BufReader::new(br),
            writer: bw,
        }
    }

    /// What the backend was sent since the last call, as
    /// "method file (languageId) text".
    async fn received(&mut self) -> Vec<String> {
        self.handle.notify("test/marker", json!({})).await.unwrap();
        let mut out = vec![];
        loop {
            let msg = recv(&mut self.reader).await;
            let method = msg["method"].as_str().unwrap();
            if method == "test/marker" {
                return out;
            }
            let doc = &msg["params"]["textDocument"];
            let file = doc["uri"].as_str().unwrap().rsplit('/').next().unwrap();
            let method = method.trim_start_matches("textDocument/");
            out.push(match method {
                "didOpen" => format!(
                    "didOpen {} ({}) {}",
                    file,
                    doc["languageId"].as_str().unwrap(),
                    doc["text"].as_str().unwrap()
                ),
                "didChange" => format!(
                    "didChange {} {}",
                    file,
                    msg["params"]["contentChanges"][0]["text"].as_str().unwrap()
                ),
                _ => format!("{} {}", method, file),
            });
        }
    }
}

async fn recv(reader: &mut BufReader<ReadHalf<DuplexStream>>) -> Value {
    let body = tokio::time::timeout(Duration::from_secs(10), read_message(reader))
        .await
        .expect("timed out waiting for a message")
        .unwrap()
        .unwrap();
    serde_json::from_str(&body).unwrap()
}

async fn send(writer: &mut WriteHalf<DuplexStream>, msg: Value) {
    let body = msg.to_string();
    let frame = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
    writer.write_all(frame.as_bytes()).await.unwrap();
}

/// A temporary project; diff buffers live in it too.
struct Project(PathBuf);

impl Project {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "diff-lsp-docs-{}-{}-{}",
            name,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        Project(dir)
    }

    fn root(&self) -> String {
        self.0.to_str().unwrap().to_string()
    }

    fn write(&self, file: &str, text: &str) {
        fs::write(self.0.join(file), text).unwrap();
    }

    /// Writes a code-review-server buffer showing line 1 of each file.
    fn write_diff(&self, buffer: &str, files: &[&str]) -> Url {
        let mut text = format!("Root: {}\nType: my-code-review\n\n", self.root());
        for file in files {
            text += &format!("modified     {}\n@@ -0,0 +1 @@\n+ line\n\n", file);
        }
        self.write(buffer, &text);
        Url::from_file_path(self.0.join(buffer)).unwrap()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn service(
    project: &Project,
    backends: &[(SupportedFileType, &Backend)],
) -> (LspService<DiffLsp>, tower_lsp::ClientSocket) {
    let backends = backends
        .iter()
        .map(|(ft, b)| (*ft, b.handle.clone()))
        .collect();
    LspService::new(|client| DiffLsp::new(client, backends, project.root()))
}

async fn open(server: &DiffLsp, uri: &Url) {
    server
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem::new(uri.clone(), "diff".into(), 1, String::new()),
        })
        .await;
}

async fn close(server: &DiffLsp, uri: &Url) {
    server
        .did_close(DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier::new(uri.clone()),
        })
        .await;
}

async fn refresh(server: &DiffLsp) {
    server
        .execute_command(ExecuteCommandParams {
            command: "refresh".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn test_reopen_and_refresh_send_only_changes() {
    let project = Project::new("reopen");
    let diff = project.write_diff("review", &["a.rs", "gone.rs"]);
    project.write("a.rs", "one");
    let mut rust = Backend::new();
    let (service, _socket) = service(&project, &[(SupportedFileType::Rust, &rust)]);
    let server = service.inner();

    open(server, &diff).await;
    assert_eq!(rust.received().await, ["didOpen a.rs (rust) one"]);
    open(server, &diff).await;
    refresh(server).await;
    assert!(rust.received().await.is_empty());

    project.write("a.rs", "two");
    refresh(server).await;
    assert_eq!(
        rust.received().await,
        ["didChange a.rs two", "didSave a.rs"]
    );
    project.write("a.rs", "three");
    open(server, &diff).await;
    assert_eq!(
        rust.received().await,
        ["didChange a.rs three", "didSave a.rs"]
    );

    fs::remove_file(project.0.join("a.rs")).unwrap();
    refresh(server).await;
    assert_eq!(rust.received().await, ["didClose a.rs"]);
}

#[tokio::test]
async fn test_buffers_share_files() {
    let project = Project::new("share");
    for file in ["a.rs", "b.rs", "c.tsx"] {
        project.write(file, "x");
    }
    let first = project.write_diff("first", &["a.rs", "c.tsx"]);
    let second = project.write_diff("second", &["a.rs", "b.rs"]);
    let (mut rust, mut ts) = (Backend::new(), Backend::new());
    let (service, _socket) = service(
        &project,
        &[
            (SupportedFileType::Rust, &rust),
            (SupportedFileType::TypeScript, &ts),
        ],
    );
    let server = service.inner();

    open(server, &first).await;
    open(server, &second).await;
    assert_eq!(
        rust.received().await,
        [
            "didOpen a.rs (rust) x",
            "didOpen b.rs (rust) x",
            "didSave b.rs"
        ]
    );
    assert_eq!(ts.received().await, ["didOpen c.tsx (typescriptreact) x"]);

    close(server, &first).await;
    assert!(rust.received().await.is_empty());
    assert_eq!(ts.received().await, ["didClose c.tsx"]);

    // A refresh that drops a file from the diff closes it, and doesn't bring
    // back the closed buffer.
    project.write_diff("second", &["b.rs"]);
    refresh(server).await;
    assert_eq!(rust.received().await, ["didClose a.rs"]);
    assert!(ts.received().await.is_empty());

    close(server, &second).await;
    assert_eq!(rust.received().await, ["didClose b.rs"]);
    assert!(server.diff_map.lock().await.is_empty());
}

#[tokio::test]
async fn test_concurrent_opens_and_refreshes_open_a_file_once() {
    let project = Project::new("concurrent");
    project.write("a.rs", "x");
    let diff = project.write_diff("review", &["a.rs"]);
    let mut rust = Backend::new();
    let (service, _socket) = service(&project, &[(SupportedFileType::Rust, &rust)]);
    let server = service.inner();

    tokio::join!(
        open(server, &diff),
        refresh(server),
        open(server, &diff),
        refresh(server)
    );
    assert_eq!(rust.received().await, ["didOpen a.rs (rust) x"]);
    tokio::join!(open(server, &diff), close(server, &diff), refresh(server));
    assert_eq!(rust.received().await, ["didClose a.rs"]);
}

#[tokio::test]
async fn test_replaced_backend_starts_empty() {
    let project = Project::new("replaced");
    project.write("a.rs", "x");
    let diff = project.write_diff("review", &["a.rs"]);
    let mut old = Backend::new();
    let (service, _socket) = service(&project, &[(SupportedFileType::Rust, &old)]);
    let server = service.inner();
    open(server, &diff).await;
    assert_eq!(old.received().await.len(), 1);

    let mut new = Backend::new();
    server
        .backends
        .write()
        .await
        .insert(SupportedFileType::Rust, new.handle.clone());
    refresh(server).await;
    assert_eq!(new.received().await, ["didOpen a.rs (rust) x"]);
    assert!(old.received().await.is_empty());
}

#[tokio::test]
async fn test_close_clears_published_diagnostics() {
    let project = Project::new("diagnostics");
    project.write("a.rs", "line");
    let diff = project.write_diff("review", &["a.rs"]);
    let source = Url::from_file_path(project.0.join("a.rs")).unwrap();
    let mut rust = Backend::new();
    let (service, socket) = service(&project, &[(SupportedFileType::Rust, &rust)]);

    let (editor_side, server_side) = duplex(64 * 1024);
    let (sr, sw) = split(server_side);
    tokio::spawn(Server::new(sr, sw, socket).serve(service));
    let (er, mut editor) = split(editor_side);
    let mut from_server = BufReader::new(er);

    send(
        &mut editor,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}}),
    )
    .await;
    let init = recv(&mut rust.reader).await;
    send(
        &mut rust.writer,
        json!({"jsonrpc": "2.0", "id": init["id"], "result": {"capabilities": {}}}),
    )
    .await;
    assert_eq!(recv(&mut from_server).await["id"], 1);
    for msg in [
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params":
            {"textDocument": {"uri": diff, "languageId": "diff", "version": 1, "text": ""}}}),
    ] {
        send(&mut editor, msg).await;
    }
    send(
        &mut rust.writer,
        json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params":
            {"uri": source, "diagnostics": [{"message": "bad", "range":
                {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 4}}}]}}),
    )
    .await;

    let mut published = async |count: usize| loop {
        let msg = recv(&mut from_server).await;
        if msg["method"] == "textDocument/publishDiagnostics" {
            assert_eq!(msg["params"]["uri"], json!(diff));
            if msg["params"]["diagnostics"].as_array().unwrap().len() == count {
                return;
            }
        }
    };
    published(1).await;
    send(
        &mut editor,
        json!({"jsonrpc": "2.0", "method": "textDocument/didClose", "params":
            {"textDocument": {"uri": diff}}}),
    )
    .await;
    published(0).await;
}
