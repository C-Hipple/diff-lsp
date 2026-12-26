//! Symlinked project roots, and names with spaces, quotes and non-ASCII
//! characters in diff headers and in the paths of the project and diff buffer.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use diff_lsp::client::{read_message, ClientForBackendServer};
use diff_lsp::diagnostics::{map_diagnostics_for_diff, DiagnosticsMode, DiagnosticsStore};
use diff_lsp::parsers::utils::{Parsable, ParsedDiff};
use diff_lsp::project_root::ProjectRoot;
use diff_lsp::server::{read_initialization_params_from_tempfile, DiffLsp};
use diff_lsp::SupportedFileType;
use serde_json::{json, Value};
use tokio::io::{duplex, split, AsyncWriteExt, BufReader};
use tower_lsp::lsp_types::*;
use tower_lsp::{LanguageServer, LspService};

const SOURCE: &str = "pub fn a() {}\n";

/// A temp dir, removed when dropped. Its own path has no symlinks.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("diff-lsp-paths-{}-{}", name, std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    #[cfg(unix)]
    fn symlink(&self, to: &str, link: &str) -> PathBuf {
        let link = self.0.join(link);
        std::os::unix::fs::symlink(self.0.join(to), &link).unwrap();
        link
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn review(file: &str) -> String {
    format!(
        "Root: /unused\nType: my-code-review\n\nmodified     {}\n\n@@ -1,1 +1,1 @@\n- old\n+ pub fn a() {{}}\n",
        file
    )
}

/// The LSP line of `+ pub fn a() {}` in [`review`].
const ADDED_LINE: u32 = 8;

fn file_uri(path: impl AsRef<Path>) -> Url {
    Url::from_file_path(path).unwrap()
}

/// A rust backend that answers every request with a location at the start of
/// the requested file, and records the messages it gets.
fn fake_backend(received: Arc<Mutex<Vec<Value>>>) -> ClientForBackendServer {
    let (client_side, backend_side) = duplex(64 * 1024);
    let (cr, cw) = split(client_side);
    let (br, mut bw) = split(backend_side);
    tokio::spawn(async move {
        let mut reader = BufReader::new(br);
        while let Ok(Some(body)) = read_message(&mut reader).await {
            let msg: Value = serde_json::from_str(&body).unwrap();
            if let Some(id) = msg.get("id") {
                let start = json!({"line": 0, "character": 0});
                let reply = json!({"jsonrpc": "2.0", "id": id, "result": [{
                    "uri": msg["params"]["textDocument"]["uri"],
                    "range": {"start": start, "end": start},
                }]})
                .to_string();
                let frame = format!("Content-Length: {}\r\n\r\n{}", reply.len(), reply);
                bw.write_all(frame.as_bytes()).await.unwrap();
            }
            received.lock().unwrap().push(msg);
        }
    });
    ClientForBackendServer::from_streams("fake".to_string(), cr, cw)
}

/// Opens `buffer` with the project at `root` and asks for the definition of
/// its added line. Returns what the backend got and the answer.
async fn open_and_goto(root: &Path, buffer: &Path) -> (Vec<Value>, Vec<Location>) {
    let received = Arc::new(Mutex::new(vec![]));
    let backends = HashMap::from([(
        SupportedFileType::Rust,
        Arc::new(fake_backend(received.clone())),
    )]);
    let root = root.to_str().unwrap().to_string();
    let (service, _socket) = LspService::new(|client| DiffLsp::new(client, backends, root));
    let server = service.inner();
    let uri = file_uri(buffer);
    server
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "diff".to_string(),
                version: 1,
                text: String::new(),
            },
        })
        .await;
    let answer = server
        .goto_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(ADDED_LINE, 9),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await
        .unwrap();
    let Some(GotoDefinitionResponse::Array(locations)) = answer else {
        panic!("no locations: {:?}", answer);
    };
    let received = received.lock().unwrap().clone();
    (received, locations)
}

/// The backend was sent `source` and asked about it; the answer has the
/// location in the diff buffer and in `returned`.
async fn check_round_trip(root: &Path, buffer: &Path, source: &Path, returned: &Path) {
    let (received, locations) = open_and_goto(root, buffer).await;
    assert_eq!(received.len(), 2, "{:?}", received);
    assert_eq!(received[0]["method"], "textDocument/didOpen");
    assert_eq!(received[0]["params"]["textDocument"]["text"], SOURCE);
    for msg in received {
        assert_eq!(
            msg["params"]["textDocument"]["uri"],
            file_uri(source).as_str()
        );
    }
    let uris: Vec<Url> = locations.into_iter().map(|l| l.uri).collect();
    assert_eq!(uris, vec![file_uri(buffer), file_uri(returned)]);
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_root_is_resolved_for_backends_only() {
    let dir = Scratch::new("symlinks");
    let source = dir.write("real/proj/src/a.rs", SOURCE);
    let buffer = dir.write("buffer", &review("src/a.rs"));
    dir.symlink("real/proj", "link");
    dir.symlink("real", "parent");
    for root in ["link", "link/", "parent/proj"] {
        let root = dir.0.join(root);
        check_round_trip(&root, &buffer, &source, &root.join("src/a.rs")).await;
    }
}

#[tokio::test]
async fn spaces_and_escaped_characters_in_paths() {
    let dir = Scratch::new("spaces");
    let source = dir.write("my proj/src dir/é a+b #1%20.rs", SOURCE);
    let buffer = dir.write("diff buffer é", &review("src dir/é a+b #1%20.rs"));
    check_round_trip(&dir.0.join("my proj"), &buffer, &source, &source).await;
}

#[cfg(unix)]
#[test]
fn editor_uris_only_change_inside_a_symlinked_root() {
    let dir = Scratch::new("uris");
    dir.write("real/a.rs", SOURCE);
    let link = dir.symlink("real", "link");
    let root = ProjectRoot::new(link.to_str().unwrap());
    let real = dir.0.join("real");
    assert_eq!(root.backend(), real.to_str().unwrap());
    let editor = |path: PathBuf| root.editor_uri(file_uri(path)).to_file_path().unwrap();
    assert_eq!(editor(real.join("a.rs")), link.join("a.rs"));
    for outside in [dir.0.join("realish/a.rs"), dir.0.join("b.rs")] {
        assert_eq!(editor(outside.clone()), outside);
    }
    let other = Url::parse("jdt://contents/real/a.class").unwrap();
    assert_eq!(root.editor_uri(other.clone()), other);

    // A root without symlinks leaves every URI as the backend wrote it.
    let plain = ProjectRoot::new(real.to_str().unwrap());
    let uri = Url::parse(&format!("{}/a%2Bb.rs", file_uri(&real))).unwrap();
    assert_eq!(plain.editor_uri(uri.clone()), uri);

    // So does one that doesn't exist.
    let missing = ProjectRoot::new("/nonexistent/proj");
    assert_eq!(missing.backend(), "/nonexistent/proj");
}

#[cfg(unix)]
#[test]
fn diagnostics_reach_a_symlinked_root() {
    let dir = Scratch::new("diagnostics");
    let source = dir.write("real/a.rs", SOURCE);
    let link = dir.symlink("real", "link");
    let root = ProjectRoot::new(link.to_str().unwrap());
    let location = json!({"uri": file_uri(&source), "range": {
        "start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 8}}});
    let params: PublishDiagnosticsParams = serde_json::from_value(json!({
        "uri": location["uri"],
        "diagnostics": [{
            "range": location["range"],
            "message": "unused",
            "relatedInformation": [{"location": location, "message": "here"}],
        }],
    }))
    .unwrap();

    let mut store = DiagnosticsStore::new();
    store.update(root.editor_diagnostics(params));
    let diff = ParsedDiff::parse(&review("a.rs")).unwrap();
    let mapped = map_diagnostics_for_diff(&diff, root.given(), &store, DiagnosticsMode::Added);
    assert_eq!(mapped.len(), 1);
    assert_eq!(mapped[0].range.start, Position::new(ADDED_LINE, 9));
    let related = mapped[0].related_information.as_ref().unwrap();
    assert_eq!(related[0].location.uri, file_uri(link.join("a.rs")));
}

#[test]
fn diagnostics_match_however_the_backend_escapes_the_name() {
    let mut store = DiagnosticsStore::new();
    store.update(PublishDiagnosticsParams {
        uri: Url::parse("file:///my%20proj/a%2Bb%40c.rs").unwrap(),
        diagnostics: vec![Diagnostic::default()],
        version: None,
    });
    assert!(store.get(&file_uri("/my proj/a+b@c.rs")).is_some());
}

#[test]
fn headers_with_spaces_and_quotes() {
    for (header, expected) in [
        ("modified     my dir/my file.rs", "my dir/my file.rs"),
        ("new file     my file.rs", "my file.rs"),
        ("deleted      my file.rs", "my file.rs"),
        ("diff --git a/my file.rs b/my file.rs", "my file.rs"),
        (r#"diff --git "a/\303\251.rs" "b/\303\251.rs""#, "é.rs"),
    ] {
        let buffer = format!(
            "Root: /tmp/my demo\nType: my-code-review\n\n{}\n\n@@ -1,1 +1,1 @@\n- a\n+ b\n",
            header
        );
        let diff = ParsedDiff::parse(&buffer).unwrap();
        assert_eq!(diff.filenames, vec![expected]);
        assert_eq!(
            diff.map_diff_line_to_src(ADDED_LINE).unwrap().file_name,
            expected
        );

        let dir = Scratch::new("headers");
        let init = dir.write("diff_lsp init", &buffer);
        let (root, _, languages) = read_initialization_params_from_tempfile(&init).unwrap();
        assert_eq!(root, "/tmp/my demo");
        assert_eq!(languages, vec![SupportedFileType::Rust], "`{}`", header);
    }
}
