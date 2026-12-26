// Diff positions are only looked up when the file on disk has the line the
// diff shows, and hover ranges come back in diff-buffer coordinates.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use diff_lsp::checkout::{keep_matching_lines, line_matches};
use diff_lsp::client::{read_message, ClientForBackendServer};
use diff_lsp::hover::map_hover_range;
use diff_lsp::parsers::utils::{InputLineNumber, LineType, Parsable, ParsedDiff};
use diff_lsp::server::DiffLsp;
use diff_lsp::SupportedFileType;
use serde_json::{json, Value};
use tokio::io::{duplex, split, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tower_lsp::lsp_types::{Position, Range, Url};
use tower_lsp::{LspService, Server};

const FIXTURE: &str = "tests/data/go_diff.bun_client";

/// A temp dir, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "diff-lsp-checkout-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn root(&self) -> &str {
        self.0.to_str().unwrap()
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn parse(text: &str) -> Arc<ParsedDiff> {
    Arc::new(ParsedDiff::parse(text).unwrap())
}

/// Writes the files `diff` shows, with filler for the lines it doesn't.
fn write_checkout(dir: &TempDir, diff: &ParsedDiff, newline: &str) {
    let mut files: BTreeMap<&str, BTreeMap<u32, String>> = BTreeMap::new();
    for (filename, line) in diff.lines_map.values() {
        if line.line_type != LineType::Removed {
            let text: String = line.line.chars().skip(diff.marker_width as usize).collect();
            files
                .entry(filename)
                .or_default()
                .insert(line.source_line_number.0, text);
        }
    }
    for (filename, lines) in files {
        let last = *lines.keys().last().unwrap();
        let text: String = (1..=last)
            .map(|n| lines.get(&n).map_or("filler", |l| l).to_string() + newline)
            .collect();
        dir.write(filename, &text);
    }
}

fn visible(diff: &ParsedDiff) -> Vec<u32> {
    let mut lines: Vec<u32> = diff
        .lines_map
        .iter()
        .filter(|(_, (_, l))| l.line_type != LineType::Removed)
        .map(|(n, _)| n.0)
        .collect();
    lines.sort();
    lines
}

/// The 1-based number of the first line equal to `text`.
fn line_no(text: &str, line: &str) -> u32 {
    text.lines().position(|l| l == line).unwrap() as u32 + 1
}

// --- comparing lines ---

#[test]
fn test_code_review_fixtures_match_their_own_checkout() {
    for fixture in [
        "go_diff.bun_client",
        "go_diff.code_review",
        "go_diff.code_review_server",
        "go_diff.code_review_server_cards",
        "full_go_diff.code_review",
    ] {
        let raw = fs::read_to_string(format!("tests/data/{}", fixture)).unwrap();
        // Editors may strip trailing whitespace from the buffer.
        let stripped: String = raw
            .lines()
            .map(|l| l.trim_end().to_string() + "\n")
            .collect();
        for newline in ["\n", "\r\n"] {
            let dir = TempDir::new();
            write_checkout(&dir, &parse(&raw), newline);
            for text in [&raw, &stripped] {
                let diff = parse(text);
                let kept = keep_matching_lines(&diff, dir.root(), |_| true);
                assert_eq!(visible(&kept), visible(&diff), "{} {:?}", fixture, newline);
                assert!(!visible(&diff).is_empty());
                for line in visible(&diff) {
                    if let Some(source_map) = diff.map_diff_line_to_src(line) {
                        assert!(
                            line_matches(dir.root(), &source_map),
                            "{}:{}",
                            fixture,
                            line
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn test_line_text_comparison() {
    let dir = TempDir::new();
    dir.write("a.go", "x := \"héllo │ 🎉\"  \r\n\treturn x\n\n");
    let matches = |diff_line: &str, source: u32| {
        let text = format!(
            "Type: code-review\nmodified a.go\n@@ -{s},9 +{s},9 @@\n  ctx\n{l}\n",
            s = source - 1,
            l = diff_line
        );
        let diff = parse(&text);
        line_matches(dir.root(), &diff.map_diff_line_to_src(5).unwrap())
    };
    assert!(matches("+ x := \"héllo │ 🎉\"", 1));
    assert!(!matches("+ x := \"hello │ 🎉\"", 1));
    assert!(matches("+ \treturn x", 2));
    // delta: line numbers before the marker, tabs expanded
    assert!(matches("70 ⋮  2 │+    return x", 2));
    assert!(!matches("70 ⋮  2 │+    return y", 2));
    assert!(matches("+ ", 3));
    assert!(!matches("+ ", 2));
    // past the end of the file
    assert!(!matches("+ ", 4));
}

#[test]
fn test_differing_lines_are_dropped() {
    let raw = fs::read_to_string(FIXTURE).unwrap();
    let diff = parse(&raw);
    let dir = TempDir::new();

    // No file at all.
    assert!(visible(&keep_matching_lines(&diff, dir.root(), |_| true)).is_empty());
    // Files that aren't asked about are left alone.
    let kept = keep_matching_lines(&diff, dir.root(), |_| false);
    assert_eq!(visible(&kept), visible(&diff));

    // One local edit only drops that line.
    write_checkout(&dir, &diff, "\n");
    let path = dir.0.join("demo.go");
    let edited = fs::read_to_string(&path).unwrap();
    fs::write(&path, edited.replace("x := Add", "y := Add")).unwrap();
    let kept = keep_matching_lines(&diff, dir.root(), |_| true);
    let edited_line = line_no(&raw, "+ \tx := Add(1, 2)");
    let mut expected = visible(&diff);
    expected.retain(|l| *l != edited_line);
    assert_eq!(visible(&kept), expected);

    // Unrelated code whose braces and blank lines happen to line up.
    let other: String = edited
        .lines()
        .map(|l| {
            if l.contains(char::is_alphanumeric) {
                "other"
            } else {
                l
            }
            .to_string()
                + "\n"
        })
        .collect();
    fs::write(&path, other).unwrap();
    assert!(visible(&keep_matching_lines(&diff, dir.root(), |_| true)).is_empty());
}

// --- hover ranges ---

fn range(start: (u32, u32), end: (u32, u32)) -> Range {
    Range::new(Position::new(start.0, start.1), Position::new(end.0, end.1))
}

#[test]
fn test_hover_range_is_mapped_or_dropped() {
    let raw = "Type: code-review\nmodified a.go\n@@ -10,3 +10,4 @@\n  one\n- old\n+ two\n+ three\n  four\n\n@@ -30,1 +31,1 @@\n+ far\n";
    let diff = parse(raw);
    let on = |line: u32, r: Range| {
        map_hover_range(&diff, line, &diff.map_diff_line_to_src(line).unwrap(), r)
    };
    // "two" is buffer line 6 and source line 11, 10 in LSP terms.
    assert_eq!(on(6, range((10, 0), (10, 3))), Some(range((6, 2), (6, 5))));
    // "one" to "two" goes past a removed line.
    assert_eq!(on(6, range((9, 1), (10, 3))), Some(range((4, 3), (6, 5))));
    // Out of the hunk, into another one, and one without the hovered line.
    assert_eq!(on(6, range((8, 0), (10, 3))), None);
    assert_eq!(on(6, range((10, 0), (30, 1))), None);
    assert_eq!(on(6, range((11, 0), (11, 1))), None);
    assert_eq!(on(6, range((10, 3), (10, 0))), None);
    assert_eq!(on(6, range((10, 0), (u32::MAX, u32::MAX))), None);
}

#[test]
fn test_hover_range_with_delta_prefix() {
    let raw = "Type: code-review\nmodified a.go\n@@ -10,1 +10,1 @@\n10 ⋮ 10 │+foo\n";
    let diff = parse(raw);
    let mapped = map_hover_range(
        &diff,
        4,
        &diff.map_diff_line_to_src(4).unwrap(),
        range((9, 0), (9, 3)),
    );
    assert_eq!(mapped, Some(range((4, 10), (4, 13))));
}

// --- through the server ---

async fn send(writer: &mut (impl AsyncWrite + Unpin), msg: Value) {
    let body = msg.to_string();
    let framed = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
    writer.write_all(framed.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

/// A backend that answers hovers with the line it was asked about (if it was
/// sent the text demo.go has now), and
/// definitions with line 10 of demo.go.  Reports a problem on each of
/// `problems` when a file is opened.
fn fake_backend(root: &str, problems: &'static [u32]) -> ClientForBackendServer {
    let target = Url::from_file_path(format!("{}/demo.go", root)).unwrap();
    let (client_side, backend_side) = duplex(64 * 1024);
    let (client_reader, client_writer) = split(client_side);
    let (reader, mut writer) = split(backend_side);
    tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        let mut sent_text = None;
        while let Ok(Some(body)) = read_message(&mut reader).await {
            let msg: Value = serde_json::from_str(&body).unwrap();
            let line = &msg["params"]["position"]["line"];
            match msg["method"].as_str() {
                Some("textDocument/didOpen") => {
                    sent_text = msg["params"]["textDocument"]["text"]
                        .as_str()
                        .map(String::from);
                }
                Some("textDocument/didChange") => {
                    sent_text = msg["params"]["contentChanges"][0]["text"]
                        .as_str()
                        .map(String::from);
                }
                _ => {}
            }
            let result = match msg["method"].as_str() {
                Some("textDocument/hover")
                    if sent_text != fs::read_to_string(target.path()).ok() =>
                {
                    json!({"contents": "outdated text"})
                }
                Some("textDocument/hover") => json!({
                    "contents": format!("line {}", line),
                    "range": {"start": {"line": line, "character": 5}, "end": {"line": line, "character": 8}},
                }),
                Some("textDocument/definition") => json!([{
                    "uri": target,
                    "range": {"start": {"line": 9, "character": 0}, "end": {"line": 9, "character": 1}},
                }]),
                _ => json!({"capabilities": {}}),
            };
            if msg["method"] == "textDocument/didOpen" && !problems.is_empty() {
                let diagnostics: Vec<Value> = problems
                    .iter()
                    .map(|l| json!({"message": "bad", "range": range((*l, 0), (*l, 1))}))
                    .collect();
                let params = json!({"uri": target, "diagnostics": diagnostics});
                let method = "textDocument/publishDiagnostics";
                send(
                    &mut writer,
                    json!({"jsonrpc": "2.0", "method": method, "params": params}),
                )
                .await;
            }
            if !msg["id"].is_null() {
                send(
                    &mut writer,
                    json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}),
                )
                .await;
            }
        }
    });
    ClientForBackendServer::from_streams("fake".to_string(), client_reader, client_writer)
}

/// The editor's end of a connection to diff-lsp.
struct Editor<R, W> {
    reader: BufReader<R>,
    writer: W,
    next_id: u64,
    warnings: Vec<String>,
    /// The latest ones published.
    diagnostics: Vec<Value>,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Editor<R, W> {
    fn new(reader: R, writer: W) -> Self {
        Editor {
            reader: BufReader::new(reader),
            writer,
            next_id: 1,
            warnings: vec![],
            diagnostics: vec![],
        }
    }

    async fn notify(&mut self, method: &str, params: Value) {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        send(&mut self.writer, msg).await;
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        send(&mut self.writer, msg).await;
        loop {
            let msg = self.recv().await;
            if msg["id"] == id {
                return msg["result"].clone();
            }
        }
    }

    async fn recv(&mut self) -> Value {
        let body = read_message(&mut self.reader).await.unwrap().unwrap();
        let msg: Value = serde_json::from_str(&body).unwrap();
        if msg["method"] == "window/showMessage" {
            self.warnings
                .push(msg["params"]["message"].as_str().unwrap().to_string());
        }
        if let Some(diagnostics) = msg["params"]["diagnostics"].as_array() {
            self.diagnostics = diagnostics.clone();
        }
        msg
    }

    async fn initialize(&mut self) {
        self.request("initialize", json!({"capabilities": {}}))
            .await;
        self.notify("initialized", json!({})).await;
    }

    async fn open(&mut self, uri: &Url) {
        let doc = json!({"uri": uri, "languageId": "diff", "version": 1, "text": ""});
        self.notify("textDocument/didOpen", json!({"textDocument": doc}))
            .await;
        // didOpen ends by publishing the buffer's diagnostics.
        while self.recv().await["method"] != "textDocument/publishDiagnostics" {}
    }

    async fn at(&mut self, method: &str, uri: &Url, line: u32) -> Value {
        let position = json!({"line": line, "character": 7});
        self.request(
            method,
            json!({"textDocument": {"uri": uri}, "position": position}),
        )
        .await
    }
}

async fn editor_for(
    root: &str,
    problems: &'static [u32],
) -> Editor<impl AsyncRead + Unpin, impl AsyncWrite + Unpin> {
    let backends = [(
        SupportedFileType::Go,
        Arc::new(fake_backend(root, problems)),
    )]
    .into();
    let (service, socket) =
        LspService::new(|client| DiffLsp::new(client, backends, root.to_string()));
    let (editor_side, server_side) = duplex(64 * 1024);
    let (server_reader, server_writer) = split(server_side);
    tokio::spawn(Server::new(server_reader, server_writer, socket).serve(service));
    let (reader, writer) = split(editor_side);
    let mut editor = Editor::new(reader, writer);
    editor.initialize().await;
    editor
}

const HOVER: &str = "textDocument/hover";
const DEFINITION: &str = "textDocument/definition";

#[tokio::test]
async fn test_matching_checkout_answers_with_a_diff_range() {
    let raw = fs::read_to_string(FIXTURE).unwrap();
    let dir = TempDir::new();
    let diff_uri = Url::from_file_path(dir.write("review", &raw)).unwrap();
    write_checkout(&dir, &parse(&raw), "\n");
    let mut editor = editor_for(dir.root(), &[]).await;
    editor.open(&diff_uri).await;

    let mul = line_no(&raw, "+ func Mul(a, b int) int {");
    let hover = editor.at(HOVER, &diff_uri, mul).await;
    assert_eq!(hover["contents"], "line 3");
    assert_eq!(
        hover["range"],
        json!(range((mul, 7), (mul, 10))),
        "{:?}",
        hover
    );
    // The definition is `}` of Add, shown in the diff.
    let definition = editor.at(DEFINITION, &diff_uri, mul).await;
    assert_eq!(definition[0]["uri"], json!(diff_uri));
    assert_eq!(definition[1]["range"]["start"]["line"], 9);
    assert_eq!(editor.warnings, Vec::<String>::new());
}

#[tokio::test]
async fn test_other_checkout_answers_nothing_and_warns_once() {
    let raw = fs::read_to_string(FIXTURE).unwrap();
    let dir = TempDir::new();
    let diff_uri = Url::from_file_path(dir.write("review", &raw)).unwrap();
    // The first line is the same; the rest isn't there yet.
    dir.write("demo.go", "package demo\n\nfunc wrong() {\n}\n");
    let mut editor = editor_for(dir.root(), &[]).await;
    editor.open(&diff_uri).await;

    let mul = line_no(&raw, "+ func Mul(a, b int) int {");
    for method in [HOVER, DEFINITION, HOVER] {
        assert_eq!(editor.at(method, &diff_uri, mul).await, Value::Null);
    }
    assert_eq!(editor.warnings.len(), 1, "{:?}", editor.warnings);
    assert!(editor.warnings[0].contains("demo.go"));
    assert!(editor.warnings[0].contains(dir.root()));

    // A line that's the same still works, but a definition on a line that
    // isn't doesn't point into the diff.
    let package = line_no(&raw, "  package demo");
    let hover = editor.at(HOVER, &diff_uri, package).await;
    assert_eq!(hover["contents"], "line 0");
    let definition = editor.at(DEFINITION, &diff_uri, package).await;
    assert_eq!(definition.as_array().unwrap().len(), 1);
    assert_ne!(definition[0]["uri"], json!(diff_uri));

    // Reopening the buffer warns again, once.
    editor.open(&diff_uri).await;
    editor.at(HOVER, &diff_uri, mul).await;
    editor.at(HOVER, &diff_uri, mul).await;
    assert_eq!(editor.warnings.len(), 2);
}

#[tokio::test]
async fn test_checking_out_the_right_commit_updates_the_backend() {
    let raw = fs::read_to_string(FIXTURE).unwrap();
    let mul = line_no(&raw, "+ func Mul(a, b int) int {");
    for before in [Some("package demo\n"), None] {
        let dir = TempDir::new();
        let diff_uri = Url::from_file_path(dir.write("review", &raw)).unwrap();
        if let Some(text) = before {
            dir.write("demo.go", text);
        }
        let mut editor = editor_for(dir.root(), &[]).await;
        editor.open(&diff_uri).await;
        assert_eq!(editor.at(HOVER, &diff_uri, mul).await, Value::Null);

        write_checkout(&dir, &parse(&raw), "\n");
        let hover = editor.at(HOVER, &diff_uri, mul).await;
        assert_eq!(hover["contents"], "line 3", "{:?}", before);
        assert_eq!(editor.warnings.len(), 1);
    }
}

#[tokio::test]
async fn test_diagnostics_skip_lines_that_differ() {
    let raw = fs::read_to_string(FIXTURE).unwrap();
    let dir = TempDir::new();
    let diff_uri = Url::from_file_path(dir.write("review", &raw)).unwrap();
    write_checkout(&dir, &parse(&raw), "\n");
    let source = fs::read_to_string(dir.0.join("demo.go")).unwrap();
    dir.write("demo.go", &source.replace("func Mul", "func Other"));

    let (mul, x) = (3, 12);
    assert!(source.lines().nth(mul).unwrap().contains("func Mul"));
    assert!(source.lines().nth(x).unwrap().contains("x := Add"));
    let mut editor = editor_for(dir.root(), &[3, 12]).await;
    editor.open(&diff_uri).await;
    // The buffer is published again when the backend's diagnostics arrive.
    while editor.diagnostics.is_empty() {
        editor.recv().await;
    }
    let published = &editor.diagnostics;
    assert_eq!(published.len(), 1, "{:?}", published);
    assert_eq!(
        published[0]["range"]["start"]["line"],
        line_no(&raw, "+ \tx := Add(1, 2)")
    );
    assert!(editor.warnings.is_empty());
}

#[tokio::test]
async fn test_missing_worktree_is_shown_to_the_user() {
    let dir = TempDir::new();
    let missing = Path::new(dir.root()).join("gone");
    let init = dir.write(
        "init",
        &format!("Root: {}\nWorktree: {}\n", dir.root(), missing.display()),
    );
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_diff-lsp"))
        .arg("--init")
        .arg(init)
        .env("HOME", dir.root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut editor = Editor::new(child.stdout.take().unwrap(), child.stdin.take().unwrap());
    editor.initialize().await;
    while editor.warnings.is_empty() {
        editor.recv().await;
    }
    assert!(editor.warnings[0].contains(missing.to_str().unwrap()));
    assert!(editor.warnings[0].contains(&format!("using {}", dir.root())));
    child.kill().await.unwrap();
}

#[test]
fn test_removed_lines_stay_removed() {
    let raw = fs::read_to_string(FIXTURE).unwrap();
    let diff = parse(&raw);
    let dir = TempDir::new();
    write_checkout(&dir, &diff, "\n");
    let kept = keep_matching_lines(&diff, dir.root(), |_| true);
    let removed = InputLineNumber(line_no(&raw, "- \treturn Add(1, 2)"));
    assert_eq!(kept.lines_map[&removed].1.line_type, LineType::Removed);
}
