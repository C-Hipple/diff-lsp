//! Implementation, call hierarchy, workspace symbols and folding through the
//! server, with in-memory backends.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use diff_lsp::call_hierarchy::{tag_item, untag_item};
use diff_lsp::client::{read_message, ClientForBackendServer};
use diff_lsp::server::DiffLsp;
use diff_lsp::workspace_symbols::parse_workspace_symbols;
use diff_lsp::SupportedFileType;
use serde_json::{json, Value};
use tokio::io::{duplex, split, AsyncWriteExt, BufReader};
use tower_lsp::lsp_types::*;
use tower_lsp::{LanguageServer, LspService};

/// Has demo.go as the diff shows it.
const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/go_checkout");

fn repo_uri(file: &str) -> String {
    format!("file://{ROOT}/{file}")
}

type Requests = Arc<Mutex<Vec<Value>>>;

/// A backend that records its requests and answers with `answer(method)`: a
/// `{"result": ..}` or `{"error": ..}`.
fn backend(
    answer: impl Fn(&str) -> Value + Send + 'static,
) -> (Arc<ClientForBackendServer>, Requests) {
    let (client_side, backend_side) = duplex(64 * 1024);
    let (cr, cw) = split(client_side);
    let (br, mut bw) = split(backend_side);
    let client = ClientForBackendServer::from_streams("fake".to_string(), cr, cw);
    let requests = Requests::default();
    let seen = requests.clone();
    tokio::spawn(async move {
        let mut reader = BufReader::new(br);
        while let Ok(Some(body)) = read_message(&mut reader).await {
            let request: Value = serde_json::from_str(&body).unwrap();
            if request.get("id").is_none() {
                continue;
            }
            let mut reply = answer(request["method"].as_str().unwrap());
            reply["jsonrpc"] = json!("2.0");
            reply["id"] = request["id"].clone();
            seen.lock().unwrap().push(request);
            let body = reply.to_string();
            let msg = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
            bw.write_all(msg.as_bytes()).await.unwrap();
        }
    });
    (Arc::new(client), requests)
}

fn service(backends: Vec<(SupportedFileType, Arc<ClientForBackendServer>)>) -> LspService<DiffLsp> {
    let backends: HashMap<_, _> = backends.into_iter().collect();
    LspService::new(|client| DiffLsp::new(client, backends, ROOT.to_string())).0
}

fn diff_uri() -> Url {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/go_diff.bun_client");
    Url::from_file_path(path).unwrap()
}

async fn open(server: &DiffLsp) {
    server
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem::new(diff_uri(), "diff".into(), 1, String::new()),
        })
        .await;
}

/// `Mul` in "+ func Mul(a, b int) int {", line 15 of the buffer and line 4 of
/// demo.go.
fn on_mul() -> TextDocumentPositionParams {
    TextDocumentPositionParams::new(
        TextDocumentIdentifier::new(diff_uri()),
        Position::new(15, 7),
    )
}

fn range(line: u32, from: u32, to: u32) -> Value {
    json!({"start": {"line": line, "character": from}, "end": {"line": line, "character": to}})
}

fn item(name: &str, uri: String, data: Option<Value>) -> Value {
    let mut item = json!({"name": name, "kind": 12, "uri": uri,
                          "range": range(3, 0, 9), "selectionRange": range(3, 5, 8)});
    if let Some(data) = data {
        item["data"] = data;
    }
    item
}

#[tokio::test]
async fn test_implementation_maps_like_definition() {
    let (go, requests) =
        backend(|_| json!({"result": [{"uri": repo_uri("demo.go"), "range": range(3, 5, 8)}]}));
    let service = service(vec![(SupportedFileType::Go, go)]);
    let server = service.inner();
    open(server).await;

    let params = |position| GotoDefinitionParams {
        text_document_position_params: position,
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let response = server.goto_implementation(params(on_mul())).await.unwrap();
    let Some(GotoDefinitionResponse::Array(locations)) = response else {
        panic!("unexpected {:?}", response);
    };
    assert_eq!(locations.len(), 2);
    assert_eq!(locations[0].uri, diff_uri());
    assert_eq!(locations[0].range.start, Position::new(15, 7));
    assert_eq!(locations[1].uri.as_str(), repo_uri("demo.go"));

    let request = requests.lock().unwrap()[0].clone();
    assert_eq!(request["method"], "textDocument/implementation");
    assert_eq!(
        request["params"]["textDocument"]["uri"],
        repo_uri("demo.go")
    );
    assert_eq!(
        request["params"]["position"],
        json!({"line": 3, "character": 5})
    );

    // A removed line has nothing to look up.
    let mut removed = on_mul();
    removed.position.line = 24;
    assert_eq!(
        server.goto_implementation(params(removed)).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn test_call_hierarchy_returns_to_the_same_backend() {
    let caller = item("Use", repo_uri("use.go"), Some(json!(["b", 2])));
    // The extension says C, the answer came from the Go backend.
    let callee = item("mul", repo_uri("mul.h"), None);
    let prepared = item("Mul", repo_uri("demo.go"), Some(json!({"id": 1})));
    let (go, requests) = backend({
        let (caller, callee, prepared) = (caller.clone(), callee.clone(), prepared.clone());
        move |method| match method {
            "textDocument/prepareCallHierarchy" => json!({"result": [prepared.clone()]}),
            "callHierarchy/incomingCalls" => {
                json!({"result": [{"from": caller, "fromRanges": [range(9, 1, 4)]}]})
            }
            _ => json!({"result": [{"to": callee, "fromRanges": [range(4, 8, 11)]}]}),
        }
    });
    let service = service(vec![(SupportedFileType::Go, go)]);
    let server = service.inner();
    open(server).await;

    let items = server
        .prepare_call_hierarchy(CallHierarchyPrepareParams {
            text_document_position_params: on_mul(),
            work_done_progress_params: Default::default(),
        })
        .await
        .unwrap()
        .unwrap();
    // Not rewritten to the diff, though its line is shown there.
    assert_eq!(items[0].uri.as_str(), repo_uri("demo.go"));
    assert_eq!(items[0].range.start.line, 3);

    let outgoing = |item| CallHierarchyOutgoingCallsParams {
        item,
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let incoming = server
        .incoming_calls(CallHierarchyIncomingCallsParams {
            item: items[0].clone(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        incoming[0].from_ranges,
        [Range::new(Position::new(9, 1), Position::new(9, 4))]
    );
    // Items from calls can be followed further.
    let calls = server
        .outgoing_calls(outgoing(incoming[0].from.clone()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(calls[0].to.uri.as_str(), repo_uri("mul.h"));
    let calls = server
        .outgoing_calls(outgoing(calls[0].to.clone()))
        .await
        .unwrap();
    assert!(calls.is_some());

    // Every item came back exactly as the backend sent it.
    let sent: Vec<Value> = requests.lock().unwrap()[1..]
        .iter()
        .map(|r| r["params"]["item"].clone())
        .collect();
    assert_eq!(sent, [prepared, caller, callee]);
}

#[test]
fn test_untagged_item_uses_the_file_extension() {
    let original: CallHierarchyItem =
        serde_json::from_value(item("f", repo_uri("a.rs"), Some(json!({"data": 1})))).unwrap();
    assert_eq!(
        untag_item(original.clone()),
        (Some(SupportedFileType::Rust), original.clone())
    );
    assert_eq!(
        untag_item(tag_item(original.clone(), SupportedFileType::Go)),
        (Some(SupportedFileType::Go), original)
    );
    let unknown: CallHierarchyItem =
        serde_json::from_value(item("f", repo_uri("Makefile"), None)).unwrap();
    assert_eq!(untag_item(unknown).0, None);
}

fn symbol(name: &str, uri: &str) -> Value {
    json!({"name": name, "kind": 12, "location": {"uri": uri, "range": range(3, 5, 8)}})
}

#[tokio::test]
async fn test_workspace_symbols_merge_backends() {
    let (rust, _) =
        backend(|_| json!({"result": [symbol("a", "file:///a.rs"), symbol("b", "file:///a.rs")]}));
    let (go, _) = backend(|_| json!({"error": {"code": -32603, "message": "boom"}}));
    let ts = || json!({"result": [symbol("c", "file:///c.ts")]});
    let (typescript, _) = backend(move |_| ts());
    let (javascript, requests) = backend(move |_| ts());
    let (python, _) = backend(|_| json!({"result": null}));
    let service = service(vec![
        (SupportedFileType::Go, go),
        (SupportedFileType::JavaScript, javascript),
        (SupportedFileType::Python, python),
        (SupportedFileType::Rust, rust),
        (SupportedFileType::TypeScript, typescript),
    ]);
    let symbols = service
        .inner()
        .symbol(WorkspaceSymbolParams {
            query: "q".to_string(),
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
    let names: Vec<_> = symbols.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "c"]);
    assert_eq!(requests.lock().unwrap()[0]["params"]["query"], "q");
}

#[test]
fn test_workspace_symbols_without_a_range() {
    let symbols = parse_workspace_symbols(json!([
        symbol("old", "file:///a.rs"),
        {"name": "new", "kind": 5, "containerName": "m", "location": {"uri": "file:///b.rs"}, "data": 1},
        {"name": "broken"},
    ]));
    assert_eq!(symbols.len(), 2);
    assert_eq!(symbols[0].location.range.start, Position::new(3, 5));
    assert_eq!(symbols[1].name, "new");
    assert_eq!(symbols[1].container_name.as_deref(), Some("m"));
    assert_eq!(symbols[1].location.uri.as_str(), "file:///b.rs");
    assert_eq!(symbols[1].location.range, Range::default());
    assert!(parse_workspace_symbols(Value::Null).is_empty());
}

#[tokio::test]
async fn test_folding_needs_no_backend() {
    let (go, requests) = backend(|_| json!({"result": null}));
    let service = service(vec![(SupportedFileType::Go, go)]);
    let server = service.inner();
    let params = FoldingRangeParams {
        text_document: TextDocumentIdentifier::new(diff_uri()),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    assert_eq!(server.folding_range(params.clone()).await.unwrap(), None);
    open(server).await;
    let folds = server.folding_range(params).await.unwrap().unwrap();
    let lines: Vec<_> = folds.iter().map(|f| (f.start_line, f.end_line)).collect();
    assert_eq!(lines, [(6, 27), (11, 27)]);
    assert!(requests.lock().unwrap().is_empty());
}
