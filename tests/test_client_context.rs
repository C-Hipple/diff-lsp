// Sessions whose root, diff text and line numbers come from the client over
// LSP rather than from an init file, and that init-file clients are unaffected.
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use diff_lsp::client::{read_message, ClientForBackendServer};
use diff_lsp::client_context::{client_root, ClientContext, PositionsMode, Startup};
use diff_lsp::diagnostics::{map_diagnostics_for_diff, DiagnosticsMode, DiagnosticsStore};
use diff_lsp::folding::folding_ranges;
use diff_lsp::parsers::utils::{is_file_header, InputLineNumber};
use diff_lsp::server::DiffLsp;
use diff_lsp::symbols::build_diff_symbols;
use diff_lsp::SupportedFileType;
use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, BufReader};
use tower_lsp::lsp_types::*;
use tower_lsp::{LanguageServer, LspService};

/// Has demo.go as the diff shows it.
const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/go_checkout");
const BUN_FIXTURE: &str = "tests/data/go_diff.bun_client";
/// Header lines at the top of the bun client's init file.
const HEADERS: usize = 5;
/// 0-based line and column of `Mul(x, 3)` in the diff without its headers.
const MUL_LINE: u32 = 20;
const MUL_COLUMN: u32 = 10;

/// The diff itself, without the init file's headers.
fn diff_text() -> String {
    let raw = fs::read_to_string(BUN_FIXTURE).unwrap();
    raw.split_inclusive('\n').skip(HEADERS).collect()
}

fn init_params(value: Value) -> InitializeParams {
    let mut params = json!({ "capabilities": {} });
    params
        .as_object_mut()
        .unwrap()
        .extend(value.as_object().unwrap().clone());
    serde_json::from_value(params).unwrap()
}

fn context(options: Value, startup: Startup) -> (ClientContext, Startup) {
    ClientContext::new(
        &init_params(json!({ "initializationOptions": options })),
        startup,
    )
}

/// The messages a backend got.
type Log = Arc<Mutex<Vec<Value>>>;

/// A gopls stand-in: hover echoes the position it was asked about, and
/// definition always points at `Mul`'s declaration, line 4 of demo.go.
fn fake_backend(root: &str) -> (ClientForBackendServer, Log) {
    let (ours, theirs) = tokio::io::duplex(1 << 16);
    let (read, write) = tokio::io::split(ours);
    let target = format!("file://{}/demo.go", root);
    let received = Log::default();
    let log = received.clone();
    tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(theirs);
        let mut read = BufReader::new(read);
        while let Ok(Some(body)) = read_message(&mut read).await {
            let msg: Value = serde_json::from_str(&body).unwrap();
            log.lock().unwrap().push(msg.clone());
            let result = match msg["method"].as_str() {
                Some("initialize") => json!({ "capabilities": {} }),
                Some("textDocument/hover") => {
                    let p = &msg["params"];
                    json!({ "contents": format!("{} {}:{}", p["textDocument"]["uri"].as_str().unwrap(),
                        p["position"]["line"], p["position"]["character"]) })
                }
                Some("textDocument/definition") => json!({ "uri": target, "range": {
                    "start": { "line": 3, "character": 5 }, "end": { "line": 3, "character": 8 } } }),
                _ => continue,
            };
            let reply = framed(&json!({ "jsonrpc": "2.0", "id": msg["id"], "result": result }));
            if write.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
        }
    });
    let client = ClientForBackendServer::from_streams("fake".to_string(), read, write);
    (client, received)
}

fn service(root: &str, startup: Startup, backend_root: &str) -> LspService<DiffLsp> {
    service_and_log(root, startup, backend_root).0
}

fn service_and_log(root: &str, startup: Startup, backend_root: &str) -> (LspService<DiffLsp>, Log) {
    let (backend, log) = fake_backend(backend_root);
    let backend = Arc::new(backend);
    let (service, _socket) = LspService::new(|client| {
        DiffLsp::new(
            client,
            HashMap::from([(SupportedFileType::Go, backend)]),
            root.to_string(),
        )
        .with_startup(startup)
    });
    (service, log)
}

fn opened(uri: &Url, language_id: &str, text: String) -> DidOpenTextDocumentParams {
    DidOpenTextDocumentParams {
        text_document: TextDocumentItem::new(uri.clone(), language_id.to_string(), 1, text),
    }
}

fn changed(uri: &Url, version: i32, text: &str) -> DidChangeTextDocumentParams {
    DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier::new(uri.clone(), version),
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.to_string(),
        }],
    }
}

fn at(uri: &Url, line: u32, character: u32) -> TextDocumentPositionParams {
    TextDocumentPositionParams::new(
        TextDocumentIdentifier::new(uri.clone()),
        Position::new(line, character),
    )
}

async fn hover(server: &DiffLsp, uri: &Url, line: u32, character: u32) -> Option<String> {
    let params = HoverParams {
        text_document_position_params: at(uri, line, character),
        work_done_progress_params: Default::default(),
    };
    match server.hover(params).await.unwrap()?.contents {
        HoverContents::Scalar(MarkedString::String(s)) => Some(s),
        other => panic!("unexpected hover {other:?}"),
    }
}

async fn definition(server: &DiffLsp, uri: &Url, line: u32, character: u32) -> Vec<Location> {
    let params = GotoDefinitionParams {
        text_document_position_params: at(uri, line, character),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    match server.goto_definition(params).await.unwrap() {
        Some(GotoDefinitionResponse::Array(locations)) => locations,
        other => panic!("unexpected definition {other:?}"),
    }
}

// --- options and startup ---

#[test]
fn positions_default_to_legacy() {
    for options in [
        json!({}),
        json!({"positions": null}),
        json!({"positions": "legacy"}),
        json!({"positions": "0-based"}),
        json!({"positions": 0}),
    ] {
        let mode = PositionsMode::from_initialization_options(Some(&options));
        assert_eq!(mode, PositionsMode::Legacy, "{options}");
    }
    assert_eq!(
        PositionsMode::from_initialization_options(None),
        PositionsMode::Legacy
    );
    assert_eq!(
        PositionsMode::from_initialization_options(Some(&json!({"positions": "lsp"}))),
        PositionsMode::Lsp
    );
}

#[test]
fn a_scanned_init_file_is_only_for_clients_with_legacy_positions() {
    let (ctx, startup) = context(json!({"diffLocations": "off"}), Startup::Scanned);
    assert_eq!(startup, Startup::Scanned);
    assert!(!ctx.client_text);

    let (ctx, startup) = context(json!({"positions": "lsp"}), Startup::Scanned);
    assert_eq!(startup, Startup::NoInitFile);
    assert!(ctx.client_text);
}

#[test]
fn an_explicit_init_file_is_always_used() {
    let (ctx, startup) = context(json!({}), Startup::Explicit);
    assert_eq!(startup, Startup::Explicit);
    assert!(!ctx.client_text);

    // 0-based lines are lines of the client's text, whatever set the root.
    let (ctx, startup) = context(json!({"positions": "lsp"}), Startup::Explicit);
    assert_eq!(startup, Startup::Explicit);
    assert!(ctx.client_text);

    let (ctx, _) = context(json!({}), Startup::NoInitFile);
    assert!(ctx.client_text);
    assert_eq!(ctx.positions, PositionsMode::Legacy);
}

#[test]
fn root_comes_from_root_uri_then_folders_then_root_path() {
    let folders = json!([{"uri": "file:///folder/", "name": "f"}]);
    let root = |v| client_root(&init_params(v));
    assert_eq!(
        root(json!({"rootUri": "file:///a%20b/c", "workspaceFolders": folders.clone()})),
        "/a b/c"
    );
    assert_eq!(
        root(json!({"rootUri": null, "workspaceFolders": folders})),
        "/folder"
    );
    assert_eq!(root(json!({"rootPath": "/path"})), "/path");
    assert_eq!(root(json!({"rootUri": "file:///"})), "/");
    assert_eq!(
        root(json!({})),
        std::env::current_dir().unwrap().to_string_lossy()
    );
}

// --- diff type ---

#[test]
fn diff_type_comes_from_the_header_then_language_id_then_options() {
    // The marker width tells the parsers apart: 2 for this layout, but always
    // 1 for magit.
    let width = |options: Value, language_id: &str, text: &str| {
        let (ctx, _) = context(options, Startup::NoInitFile);
        ctx.parse(text, Some(language_id)).map(|d| d.marker_width)
    };
    let text = diff_text();
    let cr = json!({"diffType": "code-review"});
    let magit = json!({"diffType": "magit-status"});

    assert_eq!(width(cr.clone(), "diff", &text), Some(2));
    assert_eq!(width(magit.clone(), "diff", &text), Some(1));
    assert_eq!(width(json!({}), "my-code-review", &text), Some(2));
    assert_eq!(width(magit.clone(), "code-review", &text), Some(2));
    assert_eq!(
        width(json!({"diffType": "bogus"}), "code-review", &text),
        Some(2)
    );
    let with_header = fs::read_to_string(BUN_FIXTURE).unwrap();
    assert_eq!(width(magit, "diff", &with_header), Some(2));
    // A line of the diff isn't a header.
    let quoting = format!("{text}\nType: magit-status\n");
    assert_eq!(width(cr, "diff", &quoting), Some(2));
}

// --- positions ---

#[test]
fn lsp_positions_are_zero_based_lines_of_the_text() {
    for fixture in [
        "tests/data/go_diff.code_review_server",
        "tests/data/go_diff.code_review_server_cards",
        BUN_FIXTURE,
    ] {
        let text = fs::read_to_string(fixture).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let (legacy, _) = context(json!({}), Startup::Explicit);
        let (lsp, _) = context(json!({"positions": "lsp"}), Startup::NoInitFile);
        let (legacy, lsp) = (
            legacy.parse(&text, None).unwrap(),
            lsp.parse(&text, None).unwrap(),
        );
        assert!(!lsp.lines_map.is_empty());
        assert_eq!(legacy.lines_map.len(), lsp.lines_map.len());
        assert_eq!(legacy.old_lines.len(), lsp.old_lines.len());
        for (line, old) in &lsp.old_lines {
            assert_eq!(legacy.old_lines[&InputLineNumber(line.0 + 1)], *old);
        }
        assert_eq!(legacy.sections.len(), lsp.sections.len());
        for (l, z) in legacy.sections.iter().zip(&lsp.sections) {
            assert_eq!((l.start.0, l.end.0), (z.start.0 + 1, z.end.0 + 1));
        }
        for (line, mapped) in &lsp.lines_map {
            assert_eq!(lines[line.0 as usize], mapped.1.line);
            assert_eq!(
                legacy.lines_map[&InputLineNumber(line.0 + 1)],
                mapped.clone()
            );
        }
    }
}

#[test]
fn lsp_positions_apply_to_diagnostics_symbols_and_folds() {
    let options = json!({"positions": "lsp", "diffType": "code-review"});
    let (ctx, _) = context(options, Startup::NoInitFile);
    let text = diff_text();
    let diff = ctx.parse(&text, Some("diff")).unwrap();

    // Line 14 of demo.go is `return Mul(x, 3)`, `Mul` at column 8.
    let mul = Range::new(Position::new(13, 8), Position::new(13, 11));
    let mut store = DiagnosticsStore::new();
    store.update(PublishDiagnosticsParams::new(
        Url::parse("file:///src/demo/demo.go").unwrap(),
        vec![Diagnostic::new_simple(mul, "oops".to_string())],
        None,
    ));
    let mapped = map_diagnostics_for_diff(&diff, "/src/demo", &store, DiagnosticsMode::Added);
    assert_eq!(
        mapped[0].range,
        Range::new(
            Position::new(MUL_LINE, MUL_COLUMN),
            Position::new(MUL_LINE, MUL_COLUMN + 3)
        )
    );

    let symbols = build_diff_symbols(&diff, &HashMap::new());
    let last = text.lines().count() as u32 - 1;
    assert_eq!(symbols[0].range.start.line, 6);
    assert_eq!(symbols[0].range.end.line, last);

    let folds = folding_ranges(&diff);
    let lines: Vec<&str> = text.lines().collect();
    assert!(is_file_header(lines[folds[0].start_line as usize]));
    assert!(lines[folds[1].start_line as usize].starts_with("@@"));
    assert_eq!(folds[0].end_line, last);
}

// --- server ---

#[tokio::test]
async fn client_without_init_file() {
    let service = service("", Startup::NoInitFile, ROOT);
    let server = service.inner();
    let result = server
        .initialize(init_params(json!({
            "rootUri": format!("file://{ROOT}"),
            "initializationOptions": {"positions": "lsp"},
        })))
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(result.capabilities.text_document_sync).unwrap(),
        json!({"openClose": true, "change": 1})
    );

    // Not a file, so there is only the text.
    let uri = Url::parse("untitled:Review-1").unwrap();
    let text = diff_text();
    server
        .did_open(opened(&uri, "code-review", text.clone()))
        .await;
    assert_eq!(
        hover(server, &uri, MUL_LINE, MUL_COLUMN).await.unwrap(),
        format!("file://{ROOT}/demo.go 13:8")
    );
    // `func Mul` is the text's 10th line.
    let locations = definition(server, &uri, MUL_LINE, MUL_COLUMN).await;
    assert_eq!(locations[0].uri, uri);
    assert_eq!(locations[0].range.start, Position::new(9, 7));
    assert_eq!(locations[1].uri.path(), format!("{ROOT}/demo.go"));
    let line = text.lines().nth(9).unwrap();
    assert!(line[7..].starts_with("Mul"), "{line}");

    // A full change moves everything; a stale or partial one doesn't.
    server
        .did_change(changed(&uri, 3, &format!("title\n\n{text}")))
        .await;
    server.did_change(changed(&uri, 2, &text)).await;
    let mut partial = changed(&uri, 4, "x");
    partial.content_changes[0].range = Some(Range::default());
    server.did_change(partial).await;
    let refresh = ExecuteCommandParams {
        command: "refresh".to_string(),
        ..Default::default()
    };
    server.execute_command(refresh).await.unwrap();
    assert_eq!(
        hover(server, &uri, MUL_LINE + 2, MUL_COLUMN).await.unwrap(),
        format!("file://{ROOT}/demo.go 13:8")
    );
    assert!(hover(server, &uri, 6, 0).await.is_none());

    // Text that is no longer a diff has nothing to map.
    server.did_change(changed(&uri, 5, "nothing here")).await;
    assert!(hover(server, &uri, MUL_LINE + 2, MUL_COLUMN)
        .await
        .is_none());

    server.did_change(changed(&uri, 6, &text)).await;
    assert!(hover(server, &uri, MUL_LINE, MUL_COLUMN).await.is_some());
    let close = DidCloseTextDocumentParams {
        text_document: TextDocumentIdentifier::new(uri.clone()),
    };
    server.did_close(close).await;
    assert!(hover(server, &uri, MUL_LINE, MUL_COLUMN).await.is_none());
}

/// A new diff of the same files usually comes from an edit to one of them.
#[tokio::test]
async fn a_changed_diff_updates_its_files_in_the_backend() {
    let dir = std::env::temp_dir().join(format!("diff-lsp-changed-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let root = fs::canonicalize(&dir).unwrap();
    let source = fs::read_to_string(format!("{ROOT}/demo.go")).unwrap();
    fs::write(root.join("demo.go"), &source).unwrap();
    let root_str = root.to_str().unwrap();
    let (service, log) = service_and_log("", Startup::NoInitFile, root_str);
    let server = service.inner();
    server
        .initialize(init_params(json!({
            "rootUri": format!("file://{root_str}"),
            "initializationOptions": {"positions": "LSP"},
        })))
        .await
        .unwrap();
    let uri = Url::parse("untitled:Review-1").unwrap();
    let text = diff_text();
    server
        .did_open(opened(&uri, "code-review", text.clone()))
        .await;

    let edited = format!("{source}\n// edited\n");
    fs::write(root.join("demo.go"), &edited).unwrap();
    server
        .did_change(changed(&uri, 2, &format!("title\n\n{text}")))
        .await;
    // Answered after everything sent before it was read.
    assert!(hover(server, &uri, MUL_LINE + 2, MUL_COLUMN)
        .await
        .is_some());
    let log = log.lock().unwrap();
    let texts: Vec<&Value> = log
        .iter()
        .filter(|m| m["method"] == "textDocument/didChange")
        .map(|m| &m["params"]["contentChanges"][0]["text"])
        .collect();
    assert_eq!(texts, [&json!(edited)]);
    fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn init_file_client_keeps_the_file_and_its_line_numbers() {
    // As both existing clients do: the init file has headers the buffer
    // doesn't, positions are 1-based lines of the init file, and the rootUri
    // isn't the project (the bun client sends "/").
    for startup in [Startup::Explicit, Startup::Scanned] {
        let service = service(ROOT, startup, ROOT);
        let server = service.inner();
        let result = server
            .initialize(init_params(json!({"rootUri": "file:///"})))
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(result.capabilities.text_document_sync).unwrap(),
            json!({"openClose": true, "change": 0})
        );
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(BUN_FIXTURE);
        let uri = Url::from_file_path(path).unwrap();
        server.did_open(opened(&uri, "diff", diff_text())).await;

        let line = MUL_LINE + HEADERS as u32 + 1;
        let expected = format!("file://{ROOT}/demo.go 13:8");
        assert_eq!(
            hover(server, &uri, line, MUL_COLUMN).await.unwrap(),
            expected
        );
        server.did_change(changed(&uri, 2, "")).await;
        assert_eq!(
            hover(server, &uri, line, MUL_COLUMN).await.unwrap(),
            expected
        );
        let locations = definition(server, &uri, line, MUL_COLUMN).await;
        assert_eq!(locations[0].range.start.line, 15);
    }
}

/// Reads messages from a real diff-lsp until the reply to request `id`.
async fn reply(read: &mut BufReader<tokio::process::ChildStdout>, id: u64) -> Value {
    loop {
        let body = read_message(read).await.unwrap().unwrap();
        let msg: Value = serde_json::from_str(&body).unwrap();
        if msg["id"] == id && msg.get("method").is_none() {
            return msg["result"].clone();
        }
    }
}

#[tokio::test]
async fn binary_ignores_a_stale_init_file_and_runs_without_one() {
    let dir = std::env::temp_dir().join(format!("diff-lsp-context-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let missing = dir.join("no-such-init-file");
    for stale in [false, true] {
        let tmp = dir.join(format!("tmp-{stale}"));
        fs::create_dir_all(&tmp).unwrap();
        if stale {
            fs::write(
                tmp.join("diff_lsp_old"),
                "Root: /nonexistent/stale\nWorktree: /nonexistent/wt\nmodified  a.go\n",
            )
            .unwrap();
        }
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_diff-lsp"))
            .env("HOME", &tmp)
            .env("TMPDIR", &tmp)
            .env_remove("DIFF_LSP_INIT_FILE")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut write = child.stdin.take().unwrap();
        let mut read = BufReader::new(child.stdout.take().unwrap());
        let uri = "untitled:Review-1";
        let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "capabilities": {},
            "rootUri": Url::from_file_path(&dir).unwrap(),
            "initializationOptions": {
                "positions": "lsp",
                "fetchOnStartup": false,
                "backends": {"go": {"command": missing}},
            },
        }});
        write
            .write_all(framed(&initialize).as_bytes())
            .await
            .unwrap();
        let result = reply(&mut read, 1).await;
        assert_eq!(result["capabilities"]["textDocumentSync"]["change"], 1);
        for message in [
            json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
            json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument":
                {"uri": uri, "languageId": "code-review", "version": 1, "text": diff_text()}}}),
        ] {
            write.write_all(framed(&message).as_bytes()).await.unwrap();
        }
        let folds = json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/foldingRange",
            "params": {"textDocument": {"uri": uri}}});
        // Handlers run concurrently, so the document may not be parsed yet.
        let mut folded = Value::Null;
        for _ in 0..100 {
            write.write_all(framed(&folds).as_bytes()).await.unwrap();
            folded = reply(&mut read, 2).await;
            if !folded.is_null() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let start = folded[0]["startLine"].as_u64().unwrap() as usize;
        assert!(is_file_header(diff_text().lines().nth(start).unwrap()));
        child.kill().await.unwrap();

        let log = fs::read_to_string(tmp.join(".diff-lsp.log")).unwrap();
        assert!(log.contains(&format!(
            "Using the client's root {:?}",
            dir.to_str().unwrap()
        )));
    }
    let _ = fs::remove_dir_all(&dir);
}

fn framed(message: &Value) -> String {
    let body = message.to_string();
    format!("Content-Length: {}\r\n\r\n{}", body.len(), body)
}
