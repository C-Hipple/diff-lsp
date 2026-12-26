//! Requests on removed lines, answered from the old version of the files.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use diff_lsp::client::{read_message, ClientForBackendServer};
use diff_lsp::old_side::{load_old_diff, RemovedLinesMode};
use diff_lsp::parsers::utils::{InputLineNumber, LineType, Parsable, ParsedDiff};
use diff_lsp::reverse_map::DiffLocationsMode;
use diff_lsp::server::DiffLsp;
use diff_lsp::SupportedFileType;
use serde_json::{json, Value};
use tokio::io::{duplex, split, AsyncWriteExt, BufReader};
use tower_lsp::lsp_types::*;
use tower_lsp::{LanguageServer, LspService};

const OLD_LIB: &str = "\
mod util;

pub fn keep() -> u32 {
    1
}

/// Goes away.
pub fn gone(x: u32) -> u32 {
    x + 1
}

pub fn caller() -> u32 {
    gone(keep())
}

pub fn last() {}
";

/// `gone` is deleted; `far` is added above the shown hunks' end so that later
/// lines shift.
const NEW_LIB: &str = "\
mod helper;

pub fn keep() -> u32 {
    1
}

pub fn caller() -> u32 {
    let a = keep();
    let b = a;
    let c = b;
    let d = c;
    let e = d;
    e
}

pub fn last() {}
";

const OLD_UTIL: &str = "pub fn a() {}\npub fn b() {}\npub fn c() {}\npub fn d() {}\n";
const NEW_UTIL: &str = "pub fn a() {}\npub fn b() {}\npub fn c() {}\npub fn e() {}\n";

/// The diff of the two, as code-review-server shows it.
const REVIEW: &str = "\
Project: * Review me/demo #1 *
Root: ROOT
Buffer: demo
Type: my-code-review
Title: \tdemo
Refs: \tREFS

Files changed (3 files; 9 additions, 8 deletions)

modified     src/lib.rs

@@ -1,16 +1,16 @@
- mod util;
+ mod helper;
  
  pub fn keep() -> u32 {
      1
  }
  
- /// Goes away.
- pub fn gone(x: u32) -> u32 {
-     x + 1
- }
- 
    ┌─ bob · 2 days ago
    │ - why?
    └─
  pub fn caller() -> u32 {
-     gone(keep())
+     let a = keep();
+     let b = a;
+     let c = b;
+     let d = c;
+     let e = d;
+     e
  }

renamed      src/helper.rs

@@ -3,2 +3,2 @@
  pub fn c() {}
- pub fn d() {}
+ pub fn e() {}

new file     src/new.rs

@@ -0,0 +1,1 @@
+ pub fn d() {}
";

struct Repo {
    dir: PathBuf,
    base: String,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {:?}: {:?}", args, out);
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

impl Repo {
    /// `main` has a commit that `feature`, checked out, was not branched from.
    fn new(name: &str) -> Repo {
        let dir =
            std::env::temp_dir().join(format!("diff-lsp-old-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        fs::write(dir.join("src/lib.rs"), OLD_LIB).unwrap();
        fs::write(dir.join("src/util.rs"), OLD_UTIL).unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "base"]);
        let base = git(&dir, &["rev-parse", "HEAD"]);
        git(&dir, &["branch", "feature"]);
        fs::write(dir.join("src/lib.rs"), format!("// moved on\n{}", OLD_LIB)).unwrap();
        git(&dir, &["commit", "-q", "-am", "main moves on"]);
        git(&dir, &["checkout", "-q", "feature"]);
        fs::write(dir.join("src/lib.rs"), NEW_LIB).unwrap();
        git(&dir, &["mv", "src/util.rs", "src/helper.rs"]);
        fs::write(dir.join("src/helper.rs"), NEW_UTIL).unwrap();
        fs::write(dir.join("src/new.rs"), "pub fn d() {}\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "feature"]);
        Repo { dir, base }
    }

    fn root(&self) -> &str {
        self.dir.to_str().unwrap()
    }

    fn uri(&self, path: &str) -> Url {
        Url::from_file_path(self.dir.join(path)).unwrap()
    }

    fn review(&self, refs: &str) -> String {
        REVIEW.replace("ROOT", self.root()).replace("REFS", refs)
    }
}

/// The 1-based line of `text` in the diff buffer, which is also its LSP line.
fn line_of(diff: &ParsedDiff, text: &str) -> u32 {
    diff.lines_map
        .iter()
        .filter(|(_, (_, l))| l.line == text)
        .map(|(input, _)| input.0)
        .min()
        .unwrap_or_else(|| panic!("{:?} isn't in the diff", text))
}

fn range(line: u32, start: u32, end: u32) -> Range {
    Range::new(Position::new(line, start), Position::new(line, end))
}

#[test]
fn old_line_numbers_are_recorded_next_to_the_new_ones() {
    let diff = ParsedDiff::parse(REVIEW).unwrap();
    let numbers = |text: &str| {
        let input = InputLineNumber(line_of(&diff, text));
        let old = diff.old_lines.get(&input).map(|l| l.0);
        (old, diff.lines_map[&input].1.source_line_number.0)
    };
    assert_eq!(numbers("- mod util;"), (Some(1), 1));
    assert_eq!(numbers("+ mod helper;"), (None, 1));
    assert_eq!(numbers("- pub fn gone(x: u32) -> u32 {"), (Some(8), 7));
    // After a comment card.
    assert_eq!(numbers("  pub fn caller() -> u32 {"), (Some(12), 7));
    assert_eq!(numbers("-     gone(keep())"), (Some(13), 8));
    assert_eq!(numbers("- pub fn d() {}"), (Some(4), 4));
}

#[test]
fn old_lines_of_the_fixture_match_its_hunk_headers() {
    let raw = fs::read_to_string("tests/data/go_diff.code_review_server").unwrap();
    let diff = ParsedDiff::parse(&raw).unwrap();
    for (input, (_, line)) in &diff.lines_map {
        assert_eq!(
            diff.old_lines.contains_key(input),
            line.line_type != LineType::Added
        );
    }
    // config.go: `@@ -17,18 +17,20 @@`, with a card and an added line before it.
    let input = InputLineNumber(line_of(&diff, "- \tWorkflowType string"));
    assert_eq!(diff.old_lines[&input].0, 21);
}

#[test]
fn mode_option() {
    let mode = |v: Value| RemovedLinesMode::from_initialization_options(Some(&v));
    assert_eq!(
        RemovedLinesMode::from_initialization_options(None),
        RemovedLinesMode::Off
    );
    assert_eq!(
        mode(json!({"removedLines": "base"})),
        RemovedLinesMode::Base
    );
    assert_eq!(mode(json!({"removedLines": "off"})), RemovedLinesMode::Off);
    assert_eq!(mode(json!({"removedLines": "nope"})), RemovedLinesMode::Off);
    assert_eq!(mode(json!({"removedLines": 3})), RemovedLinesMode::Off);
}

#[tokio::test]
async fn overlays_have_the_base_text() {
    let repo = Repo::new("overlays");
    // With the PR's branches, with ones that aren't there, and with the root
    // on another branch than the PR's.
    for (refs, checkout) in [
        ("main ... feature", "feature"),
        ("nope ... -nope", "feature"),
        ("main ... feature", "main"),
    ] {
        git(&repo.dir, &["checkout", "-q", checkout]);
        let diff = ParsedDiff::parse(&repo.review(refs)).unwrap();
        let old = load_old_diff(repo.root(), &diff).await.expect(refs);
        let overlays = old.overlays(SupportedFileType::Rust);
        let expected = [
            ("src/helper.rs", ""),
            ("src/lib.rs", OLD_LIB),
            ("src/new.rs", ""),
            ("src/util.rs", OLD_UTIL),
        ]
        .map(|(path, text)| (repo.uri(path), text.to_string()));
        assert_eq!(overlays.into_iter().collect::<Vec<_>>(), expected);
        assert!(old.overlays(SupportedFileType::Go).is_empty());
        assert_eq!(old.old_uri("src/helper.rs"), Some(repo.uri("src/util.rs")));
        assert_eq!(old.old_uri("src/new.rs"), None);
    }
    assert_eq!(git(&repo.dir, &["status", "--porcelain"]), "");
    assert!(!repo.base.is_empty());
}

#[tokio::test]
async fn a_base_that_does_not_match_is_not_used() {
    let repo = Repo::new("mismatch");
    let review = repo.review("main ... feature");

    // One line that differs rules out its file, not the others.
    let diff = ParsedDiff::parse(&review.replace("- pub fn d() {}", "- pub fn z() {}")).unwrap();
    let old = load_old_diff(repo.root(), &diff).await.unwrap();
    assert_eq!(old.old_uri("src/helper.rs"), None);
    assert_eq!(old.old_uri("src/lib.rs"), Some(repo.uri("src/lib.rs")));

    let shifted = review
        .replace("@@ -1,16 +1,16 @@", "@@ -2,16 +2,16 @@")
        .replace("@@ -3,2 +3,2 @@", "@@ -2,2 +2,2 @@");
    let diff = ParsedDiff::parse(&shifted).unwrap();
    assert!(load_old_diff(repo.root(), &diff).await.is_none());

    // Not a repository.
    let diff = ParsedDiff::parse(&review).unwrap();
    assert!(load_old_diff("/", &diff).await.is_none());
}

#[tokio::test]
async fn locations_map_to_the_diff_and_the_file_on_disk() {
    let repo = Repo::new("locations");
    let diff = ParsedDiff::parse(&repo.review("main ... feature")).unwrap();
    let old = load_old_diff(repo.root(), &diff).await.unwrap();
    let diff_uri = Url::parse("file:///tmp/review").unwrap();
    let map = |path: &str, r: Range, mode| {
        old.map_locations(
            SupportedFileType::Rust,
            vec![Location::new(repo.uri(path), r)],
            &diff_uri,
            mode,
        )
    };
    use DiffLocationsMode::{Both, Off, Prefer};
    let in_diff = |text: &str, start, end| {
        Location::new(diff_uri.clone(), range(line_of(&diff, text), start, end))
    };

    // A removed line is only in the diff.
    let gone = in_diff("- pub fn gone(x: u32) -> u32 {", 9, 13);
    assert_eq!(map("src/lib.rs", range(7, 7, 11), Both), vec![gone.clone()]);
    assert_eq!(map("src/lib.rs", range(7, 7, 11), Prefer), vec![gone]);
    assert_eq!(map("src/lib.rs", range(7, 7, 11), Off), vec![]);

    // An unmodified line has another number on disk.
    let caller = in_diff("  pub fn caller() -> u32 {", 9, 15);
    let caller_on_disk = Location::new(repo.uri("src/lib.rs"), range(6, 7, 13));
    assert_eq!(
        map("src/lib.rs", range(11, 7, 13), Both),
        vec![caller.clone(), caller_on_disk.clone()]
    );
    assert_eq!(map("src/lib.rs", range(11, 7, 13), Prefer), vec![caller]);
    assert_eq!(
        map("src/lib.rs", range(11, 7, 13), Off),
        vec![caller_on_disk]
    );

    // A line outside the hunks, and one in a renamed file.
    assert_eq!(
        map("src/lib.rs", range(15, 7, 11), Both),
        vec![Location::new(repo.uri("src/lib.rs"), range(15, 7, 11))]
    );
    assert_eq!(
        map("src/util.rs", range(0, 7, 8), Both),
        vec![Location::new(repo.uri("src/helper.rs"), range(0, 7, 8))]
    );

    // Files that aren't in the diff.
    let std = Location::new(Url::parse("file:///std/lib.rs").unwrap(), range(3, 0, 1));
    assert_eq!(
        old.map_locations(SupportedFileType::Rust, vec![std.clone()], &diff_uri, Both),
        vec![std]
    );

    // Lines that aren't on disk where the diff puts them.
    fs::write(repo.dir.join("src/lib.rs"), format!("//\n{}", NEW_LIB)).unwrap();
    assert_eq!(map("src/lib.rs", range(15, 7, 11), Both), vec![]);
    assert_eq!(map("src/lib.rs", range(11, 7, 13), Off), vec![]);
}

type Log = Arc<Mutex<Vec<Value>>>;

/// A backend that answers each method with the next of `answers`.
fn fake_backend(answers: Vec<(&'static str, Value)>) -> (ClientForBackendServer, Log) {
    let (ours, theirs) = duplex(64 * 1024);
    let (reader, writer) = split(ours);
    let client = ClientForBackendServer::from_streams("fake".to_string(), reader, writer);
    let log = Log::default();
    let received = log.clone();
    tokio::spawn(async move {
        let (reader, mut writer) = split(theirs);
        let mut reader = BufReader::new(reader);
        let mut answers = answers;
        let mut send = async |v: Value| {
            let body = v.to_string();
            let msg = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
            writer.write_all(msg.as_bytes()).await.unwrap();
        };
        while let Ok(Some(body)) = read_message(&mut reader).await {
            let msg: Value = serde_json::from_str(&body).unwrap();
            received.lock().unwrap().push(msg.clone());
            if msg["id"].is_null() {
                continue;
            }
            send(json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {"uri": "file:///x.rs", "diagnostics": []},
            }))
            .await;
            let next = answers.iter().position(|(m, _)| msg["method"] == *m);
            let result = next.map_or(Value::Null, |i| answers.remove(i).1);
            send(json!({"jsonrpc": "2.0", "id": msg["id"], "result": result})).await;
        }
    });
    (client, log)
}

#[tokio::test]
async fn server_answers_on_removed_lines_from_the_old_side() {
    let repo = Repo::new("server");
    let review = repo.review("main ... feature");
    let buffer = repo.dir.join("review");
    fs::write(&buffer, &review).unwrap();
    let buffer_uri = Url::from_file_path(&buffer).unwrap();
    let diff = ParsedDiff::parse(&review).unwrap();

    let (service, _socket) = LspService::new(|client| {
        DiffLsp::new(client, Default::default(), repo.root().to_string())
            .with_command_override("diff-lsp-test-no-such-lsp".to_string(), None)
    });
    let server = service.inner();
    // Nothing is sent to the backend while the option is off.
    let (off_backend, off_log) = fake_backend(vec![]);
    server
        .old_side
        .set_backend(SupportedFileType::Rust, off_backend)
        .await;
    server
        .diff_map
        .lock()
        .await
        .insert(buffer_uri.clone(), Arc::new(diff.clone()));

    let at = |line: u32, character: u32| TextDocumentPositionParams {
        text_document: TextDocumentIdentifier {
            uri: buffer_uri.clone(),
        },
        position: Position::new(line, character),
    };
    let hover = |line, character| HoverParams {
        text_document_position_params: at(line, character),
        work_done_progress_params: Default::default(),
    };
    let gone = line_of(&diff, "- pub fn gone(x: u32) -> u32 {");
    let call = line_of(&diff, "-     gone(keep())");
    assert_eq!(server.hover(hover(gone, 10)).await.unwrap(), None);
    assert!(off_log.lock().unwrap().is_empty());

    let gone_in_old = json!({"uri": repo.uri("src/lib.rs"), "range": range(7, 7, 11)});
    let (backend, log) = fake_backend(vec![
        // The first answer comes while the backend is still loading.
        ("textDocument/hover", Value::Null),
        (
            "textDocument/hover",
            json!({"contents": "fn gone", "range": range(7, 7, 11)}),
        ),
        ("textDocument/definition", json!([gone_in_old])),
        ("textDocument/references", json!([gone_in_old])),
    ]);
    server
        .old_side
        .set_backend(SupportedFileType::Rust, backend)
        .await;
    server.old_side.set_mode(RemovedLinesMode::Base);

    let result = server.hover(hover(gone, 10)).await.unwrap().unwrap();
    assert_eq!(result.range, None);
    let expected = Location::new(buffer_uri.clone(), range(gone, 9, 13));
    let result = server
        .goto_definition(GotoDefinitionParams {
            text_document_position_params: at(call, 7),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await
        .unwrap();
    assert_eq!(
        result,
        Some(GotoDefinitionResponse::Array(vec![expected.clone()]))
    );
    let result = server
        .references(ReferenceParams {
            text_document_position: at(gone, 10),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: ReferenceContext {
                include_declaration: true,
            },
        })
        .await
        .unwrap();
    assert_eq!(result, Some(vec![expected]));

    // Other lines never go to the old side.
    let sent = log.lock().unwrap().len();
    let keep = line_of(&diff, "  pub fn keep() -> u32 {");
    assert_eq!(server.hover(hover(keep, 10)).await.unwrap(), None);
    assert_eq!(log.lock().unwrap().len(), sent);

    {
        let log = log.lock().unwrap();
        let methods: Vec<&str> = log.iter().map(|m| m["method"].as_str().unwrap()).collect();
        let mut expected = vec!["textDocument/didOpen"; 4];
        expected.extend(["textDocument/hover"; 2]);
        expected.extend(["textDocument/definition", "textDocument/references"]);
        assert_eq!(methods, expected);
        assert_eq!(log[1]["params"]["textDocument"]["text"], OLD_LIB);
        assert_eq!(log[1]["params"]["textDocument"]["languageId"], "rust");
        let position = &log[4]["params"];
        assert_eq!(position["position"], json!({"line": 7, "character": 8}));
        assert_eq!(
            position["textDocument"]["uri"],
            json!(repo.uri("src/lib.rs"))
        );
    }

    // Its diagnostics aren't stored.
    assert_eq!(server.diagnostics.lock().await.len(), 0);

    // Another diff in the same backend: files it doesn't have are closed.
    let end = review.find("renamed ").unwrap();
    server.diff_map.lock().await.insert(
        buffer_uri.clone(),
        Arc::new(ParsedDiff::parse(&review[..end]).unwrap()),
    );
    server.hover(hover(gone, 10)).await.unwrap();
    let log = log.lock().unwrap();
    let methods: Vec<&str> = log[sent..]
        .iter()
        .map(|m| m["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        [
            "textDocument/didClose",
            "textDocument/didClose",
            "textDocument/didClose",
            "textDocument/hover"
        ]
    );
}
