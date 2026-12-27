//! Requests on removed lines, answered from the old version of the files.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use diff_lsp::client::{read_message, ClientForBackendServer};
use diff_lsp::client_context::Startup;
use diff_lsp::documents::read_source;
use diff_lsp::lifecycle::MAX_RESTARTS;
use diff_lsp::old_side::{load_old_diff, RemovedLinesMode, BASE_RETRY_INTERVAL};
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
        Repo { dir }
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

/// With `main` checked out where `feature` branched off, both heads have the
/// same merge base, but only one has the rename.
#[tokio::test]
async fn renames_are_found_from_a_checkout_of_the_base() {
    let repo = Repo::new("at-base");
    git(&repo.dir, &["checkout", "-q", "main"]);
    git(&repo.dir, &["reset", "-q", "--hard", "HEAD~1"]);
    let diff = ParsedDiff::parse(&repo.review("main ... feature")).unwrap();
    let old = load_old_diff(repo.root(), &diff).await.unwrap();
    assert_eq!(old.old_uri("src/helper.rs"), Some(repo.uri("src/util.rs")));
}

#[tokio::test]
async fn uncommitted_renames_are_found() {
    let repo = Repo::new("staged-rename");
    git(&repo.dir, &["mv", "src/helper.rs", "src/moved.rs"]);
    let diff = "Type: magit-status\n\nrenamed    src/helper.rs -> src/moved.rs\n\
                @@ -3,2 +3,1 @@\n pub fn c() {}\n-pub fn e() {}\n";
    fs::write(
        repo.dir.join("src/moved.rs"),
        NEW_UTIL.replace("pub fn e() {}\n", ""),
    )
    .unwrap();
    let diff = ParsedDiff::parse(diff).unwrap();
    let old = load_old_diff(repo.root(), &diff).await.unwrap();
    assert_eq!(old.old_uri("src/moved.rs"), Some(repo.uri("src/helper.rs")));
}

/// A diff of uncommitted changes is against HEAD, even if the merge base also
/// has the lines it shows.
#[tokio::test]
async fn uncommitted_changes_are_compared_with_head() {
    let repo = Repo::new("uncommitted");
    let committed = OLD_LIB.replace("last()", "renamed_on_the_branch()");
    fs::write(repo.dir.join("src/lib.rs"), &committed).unwrap();
    git(&repo.dir, &["commit", "-q", "-am", "more"]);
    let diff = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n\
                @@ -7,4 +7,1 @@\n /// Goes away.\n-pub fn gone(x: u32) -> u32 {\n-    x + 1\n-}\n";
    let diff = ParsedDiff::parse(diff).unwrap();
    let old = load_old_diff(repo.root(), &diff).await.unwrap();
    let overlays = old.overlays(SupportedFileType::Rust);
    assert_eq!(overlays[&repo.uri("src/lib.rs")], committed);
}

/// git may pair a deleted and an added file that the diff shows separately.
#[tokio::test]
async fn a_rename_shown_as_delete_and_add_keeps_the_deleted_file() {
    let repo = Repo::new("delete-add");
    let diff = "Type: my-code-review\nRefs: \tmain ... feature\n\n\
                deleted      src/util.rs\n\n@@ -1,4 +0,0 @@\n\
                - pub fn a() {}\n- pub fn b() {}\n- pub fn c() {}\n- pub fn d() {}\n\n\
                new file     src/helper.rs\n\n@@ -0,0 +1,4 @@\n\
                + pub fn a() {}\n+ pub fn b() {}\n+ pub fn c() {}\n+ pub fn e() {}\n";
    let diff = ParsedDiff::parse(diff).unwrap();
    let old = load_old_diff(repo.root(), &diff).await.unwrap();
    assert_eq!(old.old_uri("src/util.rs"), Some(repo.uri("src/util.rs")));
    assert_eq!(old.old_uri("src/helper.rs"), None);
    let diff_uri = Url::parse("file:///tmp/review").unwrap();
    let line = line_of(&diff, "- pub fn b() {}");
    assert_eq!(
        old.map_locations(
            SupportedFileType::Rust,
            vec![Location::new(repo.uri("src/util.rs"), range(1, 7, 8))],
            &diff_uri,
            DiffLocationsMode::Both,
            read_source,
        ),
        vec![Location::new(diff_uri.clone(), range(line, 9, 10))]
    );
}

/// delta expands tabs, so the shown text isn't exactly the file's.
#[tokio::test]
async fn a_delta_washed_diff_matches_its_base() {
    let repo = Repo::new("delta");
    git(&repo.dir, &["checkout", "-q", "main"]);
    fs::write(repo.dir.join("a.go"), "func a() {\n\treturn\n}\n").unwrap();
    git(&repo.dir, &["add", "."]);
    git(&repo.dir, &["commit", "-q", "-m", "go"]);
    let diff = "Type: my-code-review\n\nmodified     a.go\n\n@@ -1,3 +1,2 @@\n\
                1 ⋮  1 │ func a() {\n2 ⋮    │-    return\n3 ⋮  2 │ }\n";
    let diff = ParsedDiff::parse(diff).unwrap();
    let old = load_old_diff(repo.root(), &diff).await.unwrap();
    assert_eq!(old.old_uri("a.go"), Some(repo.uri("a.go")));

    // delta's own prefix is wider than the buffer's marker.
    let diff_uri = Url::parse("file:///tmp/review").unwrap();
    let removed = "2 ⋮    │-    return";
    let start = removed[..removed.find('-').unwrap() + 1].chars().count() as u32;
    assert_eq!(
        old.map_locations(
            SupportedFileType::Go,
            vec![Location::new(repo.uri("a.go"), range(1, 0, 1))],
            &diff_uri,
            DiffLocationsMode::Both,
            read_source,
        ),
        vec![Location::new(
            diff_uri.clone(),
            range(line_of(&diff, removed), start, start + 1)
        )]
    );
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
            read_source,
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
        old.map_locations(
            SupportedFileType::Rust,
            vec![std.clone()],
            &diff_uri,
            Both,
            read_source
        ),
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

/// The base commit may only arrive with a later `git fetch`.
#[tokio::test]
async fn a_base_that_arrives_later_is_found() {
    let repo = Repo::new("late");
    let review = repo.review("main ... feature");
    let diff = ParsedDiff::parse(&review).unwrap();
    let line = line_of(&diff, "- pub fn gone(x: u32) -> u32 {");
    let diff = Arc::new(diff);
    let buffer_uri = repo.uri("review");
    let (service, _socket) =
        LspService::new(|client| DiffLsp::new(client, Default::default(), repo.root().to_string()));
    let server = service.inner();
    server
        .diff_map
        .lock()
        .await
        .insert(buffer_uri.clone(), diff.clone());
    let (backend, _) = fake_backend(vec![("textDocument/hover", json!({"contents": "old"}))]);
    server
        .old_side
        .set_backend(SupportedFileType::Rust, backend)
        .await;
    server.old_side.set_mode(RemovedLinesMode::Base);
    let hover = || {
        server.hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier::new(buffer_uri.clone()),
                position: Position::new(line, 10),
            },
            work_done_progress_params: Default::default(),
        })
    };

    git(&repo.dir, &["branch", "-m", "main", "elsewhere"]);
    assert_eq!(hover().await.unwrap(), None);
    git(&repo.dir, &["branch", "-m", "elsewhere", "main"]);
    tokio::time::sleep(BASE_RETRY_INTERVAL).await;
    assert!(hover().await.unwrap().is_some());

    // Nothing of a closed buffer is kept.
    server
        .did_close(DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier::new(buffer_uri.clone()),
        })
        .await;
    assert_eq!(Arc::strong_count(&diff), 1);
}

/// Answers `initialize` and the first request on a removed line, then exits.
#[cfg(unix)]
const CRASHING_BACKEND: &str = r#"#!/bin/sh
echo started >> "$1"
reply() {
    body="{\"jsonrpc\":\"2.0\",\"id\":$1,\"result\":$2}"
    printf 'Content-Length: %s\r\n\r\n%s' ${#body} "$body"
}
reply 1 '{"capabilities":{}}'
# initialize, initialized, 4 didOpen, and the request
grep -m7 Content-Length > "$1.requests"
reply 2 '{"contents":"old"}'
"#;

#[cfg(unix)]
#[tokio::test]
async fn a_crashed_backend_is_restarted_a_few_times() {
    use std::os::unix::fs::PermissionsExt;

    let repo = Repo::new("crash");
    let review = repo.review("main ... feature");
    let diff = ParsedDiff::parse(&review).unwrap();
    let buffer_uri = repo.uri("review");
    let script = repo.dir.join("backend.sh");
    fs::write(&script, CRASHING_BACKEND).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let starts = repo.dir.join("starts");

    let (service, _socket) = LspService::new(|client| {
        DiffLsp::new(client, Default::default(), repo.root().to_string()).with_command_override(
            script.display().to_string(),
            Some(starts.display().to_string()),
        )
    });
    let server = service.inner();
    let line = line_of(&diff, "- pub fn gone(x: u32) -> u32 {");
    server
        .diff_map
        .lock()
        .await
        .insert(buffer_uri.clone(), Arc::new(diff));
    server.old_side.set_mode(RemovedLinesMode::Base);

    let mut answers = 0;
    for _ in 0..MAX_RESTARTS + 3 {
        let params = HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier::new(buffer_uri.clone()),
                position: Position::new(line, 10),
            },
            work_done_progress_params: Default::default(),
        };
        answers += server.hover(params).await.unwrap().is_some() as u32;
        // Lets its exit be noticed.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(answers, MAX_RESTARTS + 1);
    let starts = fs::read_to_string(&starts).unwrap();
    assert_eq!(starts.lines().count() as u32, MAX_RESTARTS + 1);
}

/// The root and diff come from the client, and lines are 0-based.
#[tokio::test]
async fn removed_lines_work_with_lsp_positions() {
    let repo = Repo::new("lsp-positions");
    let review = repo.review("main ... feature");
    let uri = Url::parse("untitled:Review-1").unwrap();
    let (service, _socket) = LspService::new(|client| {
        DiffLsp::new(client, Default::default(), String::new())
            .with_startup(Startup::NoInitFile)
            .with_command_override("diff-lsp-test-no-such-lsp".to_string(), None)
    });
    let server = service.inner();
    let params = json!({
        "capabilities": {},
        "rootUri": Url::from_file_path(repo.root()).unwrap(),
        "initializationOptions":
            {"positions": "lsp", "removedLines": "base", "fetchOnStartup": false},
    });
    server
        .initialize(serde_json::from_value(params).unwrap())
        .await
        .unwrap();
    let gone_in_old = json!({"uri": repo.uri("src/lib.rs"), "range": range(7, 7, 11)});
    let (backend, log) = fake_backend(vec![("textDocument/definition", json!([gone_in_old]))]);
    server
        .old_side
        .set_backend(SupportedFileType::Rust, backend)
        .await;
    server
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem::new(uri.clone(), "diff".into(), 1, review.clone()),
        })
        .await;

    let line = |text: &str| review.lines().position(|l| l == text).unwrap() as u32;
    let result = server
        .goto_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(line("-     gone(keep())"), 7),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await
        .unwrap();
    let gone = line("- pub fn gone(x: u32) -> u32 {");
    assert_eq!(
        result,
        Some(GotoDefinitionResponse::Array(vec![Location::new(
            uri,
            range(gone, 9, 13)
        )]))
    );
    let log = log.lock().unwrap();
    let asked = log
        .iter()
        .rfind(|m| m["method"] == "textDocument/definition");
    // `gone(keep())` is line 13 of the old file.
    assert_eq!(
        asked.unwrap()["params"]["position"],
        json!({"line": 12, "character": 5})
    );
}

#[tokio::test]
async fn closing_a_diff_closes_its_old_files() {
    let repo = Repo::new("close");
    let review = repo.review("main ... feature");
    let buffer = repo.dir.join("review");
    fs::write(&buffer, &review).unwrap();
    let uri = Url::from_file_path(&buffer).unwrap();
    let line = line_of(
        &ParsedDiff::parse(&review).unwrap(),
        "- pub fn gone(x: u32) -> u32 {",
    );
    let (service, _socket) = LspService::new(|client| {
        DiffLsp::new(client, Default::default(), repo.root().to_string())
            .with_command_override("diff-lsp-test-no-such-lsp".to_string(), None)
    });
    let server = service.inner();
    let hover = json!({"contents": "old"});
    let (backend, log) = fake_backend(vec![("textDocument/hover", hover); 2]);
    server
        .old_side
        .set_backend(SupportedFileType::Rust, backend)
        .await;
    server.old_side.set_mode(RemovedLinesMode::Base);
    let count = |method: &str| {
        let log = log.lock().unwrap();
        log.iter().filter(|m| m["method"] == method).count()
    };

    for round in 1..=2 {
        server
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(uri.clone(), "diff".into(), 1, String::new()),
            })
            .await;
        let params = HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier::new(uri.clone()),
                position: Position::new(line, 10),
            },
            work_done_progress_params: Default::default(),
        };
        assert!(server.hover(params).await.unwrap().is_some());
        assert_eq!(count("textDocument/didOpen"), 4 * round);
        server
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier::new(uri.clone()),
            })
            .await;
        for _ in 0..200 {
            if count("textDocument/didClose") == 4 * round {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(count("textDocument/didClose"), 4 * round);
    }
}

/// More requests than tower-lsp handles at once by default wait for a backend
/// that never finishes starting; another request is still answered.
#[cfg(unix)]
#[tokio::test]
async fn a_starting_backend_does_not_hold_up_other_requests() {
    let repo = Repo::new("stuck");
    let review = repo.review("main ... feature");
    let line = |text: &str| review.lines().position(|l| l == text).unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_diff-lsp"))
        .env("HOME", repo.root())
        .env("TMPDIR", repo.root())
        .env_remove("DIFF_LSP_INIT_FILE")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut write = child.stdin.take().unwrap();
    let mut read = BufReader::new(child.stdout.take().unwrap());
    let mut send = async |mut message: Value| {
        message["jsonrpc"] = json!("2.0");
        let body = message.to_string();
        let framed = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        write.write_all(framed.as_bytes()).await.unwrap();
    };
    let mut reply = async |id: u64| loop {
        let body = read_message(&mut read).await.unwrap().unwrap();
        let msg: Value = serde_json::from_str(&body).unwrap();
        if msg["id"] == id && msg.get("method").is_none() {
            return msg["result"].clone();
        }
    };

    send(json!({"id": 1, "method": "initialize", "params": {
        "capabilities": {},
        "rootUri": Url::from_file_path(repo.root()).unwrap(),
        "initializationOptions": {
            "positions": "lsp",
            "removedLines": "base",
            "fetchOnStartup": false,
            "backends": {"rust": {"command": "sh", "args": ["-c", "cat > /dev/null"]}},
        },
    }}))
    .await;
    reply(1).await;
    send(json!({"method": "initialized", "params": {}})).await;
    let document = json!({"uri": "untitled:Review-1"});
    let mut opened = document.clone();
    opened["languageId"] = json!("diff");
    opened["version"] = json!(1);
    opened["text"] = json!(review);
    send(json!({"method": "textDocument/didOpen", "params": {"textDocument": opened}})).await;
    for id in 2..10 {
        send(json!({"id": id, "method": "textDocument/hover", "params": {
            "textDocument": document,
            "position": {"line": line("- pub fn gone(x: u32) -> u32 {"), "character": 10},
        }}))
        .await;
    }
    send(
        json!({"id": 10, "method": "textDocument/foldingRange", "params": {
            "textDocument": document,
        }}),
    )
    .await;
    let folds = tokio::time::timeout(std::time::Duration::from_secs(10), reply(10)).await;
    assert!(folds.expect("folding is stuck").is_array());
}

/// Each language's backend may have the files of another version of the diff.
#[tokio::test]
async fn closing_a_refreshed_diff_closes_its_files_in_every_backend() {
    let repo = Repo::new("close-refreshed");
    fs::write(repo.dir.join("a.go"), "package a\n").unwrap();
    git(&repo.dir, &["add", "."]);
    git(&repo.dir, &["commit", "-q", "-m", "go"]);
    let buffer = repo.dir.join("review");
    let hunk = |file: &str, line: &str| {
        format!(
            "diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n@@ -1,1 +0,0 @@\n-{line}\n"
        )
    };
    let text = hunk("src/lib.rs", "mod helper;") + &hunk("a.go", "package a");
    fs::write(&buffer, &text).unwrap();
    let uri = Url::from_file_path(&buffer).unwrap();
    // Without the socket: messages to a client that reads none would block.
    let (service, _) = LspService::new(|client| {
        DiffLsp::new(client, Default::default(), repo.root().to_string())
            .with_command_override("diff-lsp-test-no-such-lsp".to_string(), None)
    });
    let server = service.inner();
    server.old_side.set_mode(RemovedLinesMode::Base);
    let mut logs = vec![];
    for (file_type, line) in [(SupportedFileType::Rust, 5), (SupportedFileType::Go, 10)] {
        let answer = json!({"contents": "old"});
        let (backend, log) = fake_backend(vec![("textDocument/hover", answer)]);
        server.old_side.set_backend(file_type, backend).await;
        logs.push(log);
        // Parsed anew each time.
        server
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(uri.clone(), "diff".into(), 1, String::new()),
            })
            .await;
        let params = HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier::new(uri.clone()),
                position: Position::new(line, 3),
            },
            work_done_progress_params: Default::default(),
        };
        assert!(server.hover(params).await.unwrap().is_some());
    }
    server
        .did_close(DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier::new(uri.clone()),
        })
        .await;
    for log in logs {
        let closed = || {
            let log = log.lock().unwrap();
            log.iter().any(|m| m["method"] == "textDocument/didClose")
        };
        for _ in 0..200 {
            if closed() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(closed());
    }
}
