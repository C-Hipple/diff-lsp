// Hover format, progress and messages, run through the whole server: a scripted
// editor on one side and in-memory backends on the other.
use std::sync::Arc;
use std::time::Duration;

use diff_lsp::client::{read_message, ClientForBackendServer};
use diff_lsp::server::DiffLsp;
use diff_lsp::SupportedFileType;
use serde_json::{json, Value};
use tokio::io::{duplex, split, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::time::timeout;
use tower_lsp::{LspService, Server};

const CREATE: &str = "window/workDoneProgress/create";

/// One end of an in-memory connection.
struct Peer {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
}

impl Peer {
    fn new(stream: DuplexStream) -> Self {
        let (r, w) = split(stream);
        Peer {
            reader: BufReader::new(r),
            writer: w,
        }
    }

    async fn recv(&mut self) -> Value {
        let body = timeout(Duration::from_secs(10), read_message(&mut self.reader))
            .await
            .expect("no message arrived")
            .unwrap()
            .unwrap();
        serde_json::from_str(&body).unwrap()
    }

    async fn send(&mut self, msg: Value) {
        let body = msg.to_string();
        let framed = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        self.writer.write_all(framed.as_bytes()).await.unwrap();
        self.writer.flush().await.unwrap();
    }

    async fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await;
    }

    async fn reply(&mut self, request: &Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
            .await;
    }

    async fn progress(&mut self, token: &str, value: Value) {
        self.notify("$/progress", json!({"token": token, "value": value}))
            .await;
    }

    async fn message(&mut self, text: &str) {
        self.notify("window/showMessage", json!({"type": 3, "message": text}))
            .await;
    }

    /// Editor side: accepts the next create request and returns its token.
    async fn accept_create(&mut self) -> String {
        let create = self.recv().await;
        assert_eq!(create["method"], CREATE, "{create}");
        self.reply(&create, Value::Null).await;
        create["params"]["token"].as_str().unwrap().to_string()
    }

    async fn expect_progress(&mut self, token: &str) -> Value {
        let msg = self.recv().await;
        assert_eq!(msg["method"], "$/progress", "{msg}");
        assert_eq!(msg["params"]["token"], token);
        msg["params"]["value"].clone()
    }

    async fn expect_message(&mut self, text: &str) {
        let msg = self.recv().await;
        assert_eq!(msg["method"], "window/showMessage", "{msg}");
        assert_eq!(msg["params"]["message"], text);
    }
}

fn progress_capable() -> Value {
    json!({"window": {"workDoneProgress": true}})
}

fn start(names: &[(SupportedFileType, &str)]) -> (Peer, Vec<Peer>) {
    let mut backends = std::collections::HashMap::new();
    let mut backend_ends = vec![];
    for (file_type, name) in names {
        let (client_side, backend_side) = duplex(64 * 1024);
        let (r, w) = split(client_side);
        let client = ClientForBackendServer::from_streams(name.to_string(), r, w);
        backends.insert(*file_type, Arc::new(client));
        backend_ends.push(Peer::new(backend_side));
    }
    let (service, socket) = LspService::new(|c| DiffLsp::new(c, backends, "/repo".to_string()));
    let (editor, server_side) = duplex(1024);
    let (r, w) = split(server_side);
    tokio::spawn(Server::new(r, w, socket).serve(service));
    (Peer::new(editor), backend_ends)
}

async fn send_initialize(editor: &mut Peer, capabilities: Value) {
    editor
        .send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                     "params": {"capabilities": capabilities}}))
        .await;
}

/// Starts the server with one backend called `ra` and completes the handshake.
async fn start_one(capabilities: Value) -> (Peer, Peer) {
    let (mut editor, mut backends) = start(&[(SupportedFileType::Rust, "/opt/bin/ra")]);
    let mut backend = backends.remove(0);
    send_initialize(&mut editor, capabilities).await;
    answer_initialize(&mut backend).await;
    assert_eq!(editor.recv().await["id"], 1);
    editor.notify("initialized", json!({})).await;
    assert_eq!(backend.recv().await["method"], "initialized");
    (editor, backend)
}

async fn answer_initialize(backend: &mut Peer) {
    let init = backend.recv().await;
    assert_eq!(init["method"], "initialize");
    backend.reply(&init, json!({"capabilities": {}})).await;
}

async fn declared_capabilities(editor_capabilities: Value) -> Value {
    let (mut editor, mut backends) = start(&[(SupportedFileType::Rust, "ra")]);
    send_initialize(&mut editor, editor_capabilities).await;
    backends[0].recv().await["params"]["capabilities"].clone()
}

#[tokio::test]
async fn test_backends_are_told_what_the_editor_supports() {
    let caps = declared_capabilities(json!({})).await;
    let hover = &caps["textDocument"]["hover"];
    assert_eq!(hover["contentFormat"], json!(["markdown", "plaintext"]));
    assert!(caps["window"].is_null());

    let caps = declared_capabilities(json!({
        "textDocument": {"hover": {"contentFormat": ["plaintext"]}},
        "window": {"workDoneProgress": true}
    }))
    .await;
    let hover = &caps["textDocument"]["hover"];
    assert_eq!(hover["contentFormat"], json!(["plaintext"]));
    assert_eq!(caps["window"], json!({"workDoneProgress": true}));
}

#[cfg(unix)]
#[tokio::test]
async fn test_lazily_started_backend_is_told_what_the_editor_supports() {
    let dir = std::env::temp_dir().join(format!("diff-lsp-events-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (script, received) = (dir.join("fake.sh"), dir.join("received"));
    let resp = r#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}"#;
    std::fs::write(
        &script,
        format!(
            "printf 'Content-Length: {}\\r\\n\\r\\n%s' '{}'; cat >{}",
            resp.len(),
            resp,
            received.display()
        ),
    )
    .unwrap();
    let root = env!("CARGO_MANIFEST_DIR").to_string();
    let (service, socket) = LspService::new(|c| {
        DiffLsp::new(c, Default::default(), root.clone())
            .with_command_override("sh".to_string(), Some(script.display().to_string()))
    });
    let (editor, server_side) = duplex(64 * 1024);
    let (r, w) = split(server_side);
    tokio::spawn(Server::new(r, w, socket).serve(service));
    let mut editor = Peer::new(editor);

    send_initialize(
        &mut editor,
        json!({"textDocument": {"hover": {"contentFormat": ["plaintext"]}},
               "window": {"workDoneProgress": true}}),
    )
    .await;
    editor.recv().await;
    editor.notify("initialized", json!({})).await;
    let uri = format!("file://{root}/tests/data/go_diff.code_review_server");
    editor
        .notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri, "languageId": "x", "version": 1, "text": ""}}),
        )
        .await;

    let mut sent = String::new();
    for _ in 0..200 {
        sent = std::fs::read_to_string(&received).unwrap_or_default();
        if sent.contains("\"initialized\"") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(sent.contains(r#""contentFormat":["plaintext"]"#), "{sent}");
    assert!(sent.contains(r#""workDoneProgress":true"#), "{sent}");
}

#[tokio::test]
async fn test_progress_is_created_first_and_kept_in_order() {
    let (mut editor, mut backend) = start_one(progress_capable()).await;
    // The backend's own create request is still answered.
    backend
        .send(json!({"jsonrpc": "2.0", "id": 7, "method": CREATE, "params": {"token": "t"}}))
        .await;
    assert_eq!(
        backend.recv().await,
        json!({"jsonrpc": "2.0", "id": 7, "result": null})
    );
    backend
        .progress(
            "t",
            json!({"kind": "begin", "title": "Indexing", "cancellable": true}),
        )
        .await;
    let token = editor.accept_create().await;
    assert_eq!(
        editor.expect_progress(&token).await,
        json!({"kind": "begin", "title": "ra: Indexing", "cancellable": false})
    );
    backend
        .progress(
            "t",
            json!({"kind": "report", "message": "1/2", "percentage": 50}),
        )
        .await;
    assert_eq!(
        editor.expect_progress(&token).await,
        json!({"kind": "report", "message": "1/2", "percentage": 50})
    );
    backend.progress("t", json!({"kind": "end"})).await;
    assert_eq!(editor.expect_progress(&token).await, json!({"kind": "end"}));

    // Using the token again is a new progress for the editor.
    backend
        .progress("t", json!({"kind": "begin", "title": "Again"}))
        .await;
    assert_ne!(editor.accept_create().await, token);
}

#[tokio::test]
async fn test_same_token_from_two_backends() {
    // C and C++ both run clangd, so even the names are equal.
    let (mut editor, mut backends) = start(&[
        (SupportedFileType::C, "clangd"),
        (SupportedFileType::Cpp, "clangd"),
    ]);
    send_initialize(&mut editor, progress_capable()).await;
    // The order in which they are initialized isn't fixed.
    let (first, second) = backends.split_at_mut(1);
    tokio::join!(
        answer_initialize(&mut first[0]),
        answer_initialize(&mut second[0])
    );
    assert_eq!(editor.recv().await["id"], 1);
    editor.notify("initialized", json!({})).await;

    let mut tokens = vec![];
    for (backend, title) in backends.iter_mut().zip(["one", "two"]) {
        backend
            .progress("t", json!({"kind": "begin", "title": title}))
            .await;
        let token = editor.accept_create().await;
        let begin = editor.expect_progress(&token).await;
        assert_eq!(begin["title"], format!("clangd: {title}"));
        tokens.push(token);
    }
    assert_ne!(tokens[0], tokens[1]);
    backends[0].progress("t", json!({"kind": "end"})).await;
    assert_eq!(editor.expect_progress(&tokens[0]).await["kind"], "end");
    backends[1].progress("t", json!({"kind": "end"})).await;
    assert_eq!(editor.expect_progress(&tokens[1]).await["kind"], "end");
}

#[tokio::test]
async fn test_progress_before_initialized_is_held() {
    let (mut editor, mut backends) = start(&[(SupportedFileType::Rust, "ra")]);
    let backend = &mut backends[0];
    send_initialize(&mut editor, progress_capable()).await;
    let init = backend.recv().await;
    backend
        .progress("t", json!({"kind": "begin", "title": "Loading"}))
        .await;
    backend.message("early").await;
    backend.reply(&init, json!({"capabilities": {}})).await;

    // Only the initialize response arrives until the editor says `initialized`.
    assert_eq!(editor.recv().await["id"], 1);
    let early = timeout(Duration::from_millis(200), read_message(&mut editor.reader)).await;
    assert!(early.is_err(), "sent before initialized: {early:?}");

    editor.notify("initialized", json!({})).await;
    let (a, b) = (editor.recv().await, editor.recv().await);
    let (create, message) = if a["method"] == CREATE {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(message["params"]["message"], "ra: early");
    editor.reply(&create, Value::Null).await;
    let token = create["params"]["token"].as_str().unwrap();
    assert_eq!(editor.expect_progress(token).await["title"], "ra: Loading");
}

#[tokio::test]
async fn test_unanswered_create_holds_up_nothing_else() {
    let (mut editor, mut backend) = start_one(progress_capable()).await;
    backend
        .progress("t", json!({"kind": "begin", "title": "Indexing"}))
        .await;
    let create = editor.recv().await;
    assert_eq!(create["method"], CREATE);

    // The editor stays silent; the backend is still read and answered.
    for i in 0..1000 {
        let report = json!({"kind": "report", "message": format!("{i}/1000")});
        backend.progress("t", report).await;
    }
    backend
        .progress("t", json!({"kind": "report", "percentage": 99}))
        .await;
    backend.progress("t", json!({"kind": "end"})).await;
    backend
        .send(
            json!({"jsonrpc": "2.0", "id": 8, "method": "workspace/configuration",
                     "params": {"items": [{}]}}),
        )
        .await;
    assert_eq!(backend.recv().await["result"], json!([null]));
    backend.message("hello").await;
    editor.expect_message("ra: hello").await;

    // Once it answers it gets the begin, the latest report and the end.
    editor.reply(&create, Value::Null).await;
    let token = create["params"]["token"].as_str().unwrap();
    assert_eq!(editor.expect_progress(token).await["kind"], "begin");
    assert_eq!(
        editor.expect_progress(token).await,
        json!({"kind": "report", "message": "999/1000", "percentage": 99})
    );
    assert_eq!(editor.expect_progress(token).await["kind"], "end");
}

#[tokio::test]
async fn test_editor_that_stops_reading_does_not_block_the_backend() {
    let (_editor, mut backend) = start_one(progress_capable()).await;
    // Far more than the 1 KiB the editor's pipe holds.
    for i in 0..500 {
        backend.message(&format!("message {i}")).await;
    }
    backend
        .send(json!({"jsonrpc": "2.0", "id": 8, "method": CREATE, "params": {"token": "t"}}))
        .await;
    assert_eq!(backend.recv().await["id"], 8);
}

#[tokio::test]
async fn test_refused_or_unsupported_progress_is_not_sent() {
    let (mut editor, mut backend) = start_one(progress_capable()).await;
    backend
        .progress("t", json!({"kind": "begin", "title": "Indexing"}))
        .await;
    let create = editor.recv().await;
    editor
        .send(json!({"jsonrpc": "2.0", "id": create["id"],
                     "error": {"code": -32603, "message": "no"}}))
        .await;
    backend.progress("t", json!({"kind": "end"})).await;
    backend.message("after").await;
    editor.expect_message("ra: after").await;

    let (mut editor, mut backend) = start_one(json!({})).await;
    backend
        .progress("t", json!({"kind": "begin", "title": "Indexing"}))
        .await;
    backend.message("after").await;
    editor.expect_message("ra: after").await;
}

#[tokio::test]
async fn test_progress_ends_when_the_backend_dies() {
    let (mut editor, mut backend) = start_one(progress_capable()).await;
    backend
        .progress("t", json!({"kind": "begin", "title": "Indexing"}))
        .await;
    let token = editor.accept_create().await;
    editor.expect_progress(&token).await;
    drop(backend);
    // A message about the crash may come first.
    let end = loop {
        let msg = editor.recv().await;
        if msg["method"] != "window/showMessage" {
            break msg;
        }
    };
    assert_eq!(end["method"], "$/progress", "{end}");
    assert_eq!(
        end["params"],
        json!({"token": token, "value": {"kind": "end", "message": "ra stopped"}})
    );
}

#[tokio::test]
async fn test_log_messages_and_malformed_notifications_are_not_forwarded() {
    let (mut editor, mut backend) = start_one(progress_capable()).await;
    backend
        .notify("window/logMessage", json!({"type": 3, "message": "noise"}))
        .await;
    // A partial result, a report without a begin, and malformed parameters.
    let partial = json!({"token": 5, "value": [{"uri": "file:///x"}]});
    backend.notify("$/progress", partial).await;
    backend
        .progress("unknown", json!({"kind": "report", "percentage": 5}))
        .await;
    backend.notify("$/progress", Value::Null).await;
    backend.notify("window/showMessage", json!([1])).await;
    backend.message("real").await;
    editor.expect_message("ra: real").await;
}
