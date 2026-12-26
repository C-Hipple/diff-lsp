// Backend processes over their lifetime: crashing, answering ContentModified,
// and being stopped together with diff-lsp. The process tests run the real
// diff-lsp binary against a shell script standing in for gopls.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use diff_lsp::client::{read_message, ClientForBackendServer, ResponseError};
use diff_lsp::server::spawn_backend;
use diff_lsp::SupportedFileType;
use serde_json::{json, Value};
use tokio::io::{duplex, split, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(10);

/// Answers `initialize` (always our request 1) and records all other input.
const FAKE_BACKEND: &str = r#"#!/bin/sh
echo $$ >> "$FAKE_DIR/pids"
read -r header
body='{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}'
printf 'Content-Length: %s\r\n\r\n%s' ${#body} "$body"
# fd 3 keeps stdout open; closing it would look like an exit.
exec cat 3>&1 >> "$FAKE_DIR/input.$$"
"#;

const REVIEW: &str = "Project: * Review me/proj #1 *
Root: ROOT
Buffer: proj
Type: my-code-review

Files changed (1 files; 1 additions, 0 deletions)

modified     main.go

@@ -1,2 +1,3 @@
  package main
  
+ func Hello() {}
";
const HELLO_LINE: u32 = 13;

struct Session {
    dir: PathBuf,
    process: Child,
    /// Owns diff-lsp's stdin; aborting it closes the pipe.
    stdin_pump: JoinHandle<()>,
    editor: ClientForBackendServer,
    notifications: UnboundedReceiver<Value>,
}

impl Session {
    async fn start(name: &str) -> Session {
        let dir = std::env::temp_dir().join(format!(
            "diff-lsp-lifecycle-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::create_dir_all(dir.join("proj")).unwrap();
        // The root goes through a symlink, which backends must not see.
        std::os::unix::fs::symlink(dir.join("proj"), dir.join("link")).unwrap();
        let gopls = dir.join("bin/gopls");
        fs::write(&gopls, FAKE_BACKEND).unwrap();
        fs::set_permissions(&gopls, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            dir.join("proj/main.go"),
            "package main\n\nfunc Hello() {}\n",
        )
        .unwrap();
        let review = REVIEW.replace("ROOT", dir.join("link").to_str().unwrap());
        fs::write(dir.join("review"), review).unwrap();

        let path = format!(
            "{}:{}",
            dir.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let mut process = Command::new(env!("CARGO_BIN_EXE_diff-lsp"))
            .arg("--init")
            .arg(dir.join("review"))
            .env("HOME", &dir)
            .env("PATH", path)
            .env("FAKE_DIR", &dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (mut stdin, stdout) = (process.stdin.take().unwrap(), process.stdout.take());
        let (editor_out, mut pump_in) = duplex(64 * 1024);
        let stdin_pump = tokio::spawn(async move {
            let _ = tokio::io::copy(&mut pump_in, &mut stdin).await;
        });
        let editor = ClientForBackendServer::from_streams(
            "diff-lsp".to_string(),
            stdout.unwrap(),
            editor_out,
        );
        let (tx, notifications) = unbounded_channel();
        editor.set_notification_handler(tx);
        editor.initialize().await.unwrap();
        editor.initialized().await;
        editor
            .notify(
                "textDocument/didOpen",
                json!({"textDocument": {"uri": format!("file://{}", dir.join("review").display()),
                       "languageId": "diff", "version": 1, "text": ""}}),
            )
            .await
            .unwrap();
        let session = Session {
            dir,
            process,
            stdin_pump,
            editor,
            notifications,
        };
        // diff-lsp handles messages concurrently; a hover must not overtake this.
        until(|| {
            let pid = session.pids().pop().unwrap_or_default();
            session.input(&pid).contains("textDocument/didOpen")
        })
        .await;
        session
    }

    fn pids(&self) -> Vec<String> {
        let pids = fs::read_to_string(self.dir.join("pids")).unwrap_or_default();
        pids.lines().map(str::to_string).collect()
    }

    /// Everything the backend process with this pid was sent.
    fn input(&self, pid: &str) -> String {
        fs::read_to_string(self.dir.join(format!("input.{}", pid))).unwrap_or_default()
    }

    /// Hovers and waits for the request to reach the `n`th backend process,
    /// which never answers.
    async fn hover_until_received(&self, n: usize) {
        let params = json!({
            "textDocument": {"uri": format!("file://{}", self.dir.join("review").display())},
            "position": {"line": HELLO_LINE, "character": 8},
        });
        tokio::select! {
            res = self.editor.request("textDocument/hover", params) => panic!("answered: {:?}", res),
            _ = until(|| {
                self.pids().get(n).is_some_and(|pid| self.input(pid).contains("textDocument/hover"))
            }) => {}
        }
    }

    async fn next_message(&mut self) -> String {
        tokio::time::timeout(WAIT, async {
            loop {
                let msg = self.notifications.recv().await.expect("diff-lsp is gone");
                if msg["method"] == "window/showMessage" {
                    return msg["params"]["message"].as_str().unwrap().to_string();
                }
            }
        })
        .await
        .expect("no window/showMessage")
    }

    /// Waits for diff-lsp to end and checks its last backend ended too.
    async fn assert_stops(mut self) {
        let status = tokio::time::timeout(Duration::from_secs(5), self.process.wait()).await;
        assert!(status
            .expect("diff-lsp is still running")
            .unwrap()
            .success());
        let pid = self.pids().pop().unwrap();
        assert!(!Path::new("/proc").join(&pid).exists(), "orphaned backend");
        let input = self.input(&pid);
        let shutdown = input.find(r#""method":"shutdown""#).expect("no shutdown");
        let exit = input.find(r#""method":"exit""#).expect("no exit");
        assert!(shutdown < exit);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

async fn until(cond: impl Fn() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < WAIT, "timed out waiting");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn kill(pid: &str) {
    let status = std::process::Command::new("kill")
        .args(["-9", pid])
        .status();
    assert!(status.unwrap().success());
}

#[tokio::test]
async fn test_crashed_backend_is_restarted_with_its_files_then_disabled() {
    let mut session = Session::start("crash").await;
    for n in 0..4 {
        session.hover_until_received(n).await;
        let pid = session.pids()[n].clone();
        // Every process got the diff's source file, once.
        let input = session.input(&pid);
        assert_eq!(input.matches("textDocument/didOpen").count(), 1);
        assert!(input.contains(r"func Hello() {}"));
        // The one requests ask about.
        let source = fs::canonicalize(session.dir.join("proj/main.go")).unwrap();
        assert!(
            input.contains(&format!(r#""uri":"file://{}""#, source.display())),
            "{}",
            input
        );
        assert!(!input.contains("/link/main.go"), "{}", input);

        kill(&pid);
        // Reported right away, without waiting for another request.
        let message = session.next_message().await;
        if n < 3 {
            assert!(message.contains("gopls exited unexpectedly"), "{}", message);
        } else {
            assert_eq!(message, "gopls crashed 4 times; Go features disabled");
        }
    }
    let params = json!({
        "textDocument": {"uri": format!("file://{}", session.dir.join("review").display())},
        "position": {"line": HELLO_LINE, "character": 8},
    });
    let hover = session.editor.request("textDocument/hover", params).await;
    assert_eq!(hover.unwrap(), Value::Null);
    assert_eq!(session.pids().len(), 4);
    let _ = fs::remove_dir_all(&session.dir);
}

#[tokio::test]
async fn test_exit_stops_everything_while_stdin_is_open() {
    let session = Session::start("exit").await;
    session.hover_until_received(0).await;
    session
        .editor
        .request("shutdown", Value::Null)
        .await
        .unwrap();
    session.editor.notify("exit", Value::Null).await.unwrap();
    session.assert_stops().await;
}

#[tokio::test]
async fn test_closed_stdin_stops_everything() {
    let session = Session::start("eof").await;
    session.hover_until_received(0).await;
    session.stdin_pump.abort();
    session.assert_stops().await;
}

/// A client whose backend answers the first `errors` requests with `code`.
/// Also returns the number of requests the backend saw.
async fn request_with_errors(errors: usize, code: i64) -> (anyhow::Result<Value>, usize) {
    let (ours, theirs) = duplex(64 * 1024);
    let (reader, writer) = split(ours);
    let client = ClientForBackendServer::from_streams("fake".to_string(), reader, writer);
    let (seen_tx, mut seen) = unbounded_channel();
    let backend = tokio::spawn(async move {
        let (reader, mut writer) = split(theirs);
        let mut reader = BufReader::new(reader);
        for n in 0.. {
            let Ok(Some(body)) = read_message(&mut reader).await else {
                break;
            };
            let request: Value = serde_json::from_str(&body).unwrap();
            let mut answer = json!({"jsonrpc": "2.0", "id": request["id"]});
            if n < errors {
                answer["error"] = json!({"code": code, "message": "content modified"});
            } else {
                answer["result"] = request["params"].clone();
            }
            let body = answer.to_string();
            let framed = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
            seen_tx.send(()).unwrap();
            writer.write_all(framed.as_bytes()).await.unwrap();
        }
    });
    let res = client.request("textDocument/hover", json!({"x": 1})).await;
    backend.abort();
    let mut count = 0;
    while seen.try_recv().is_ok() {
        count += 1;
    }
    (res, count)
}

#[tokio::test]
async fn test_content_modified_is_retried() {
    let (res, count) = request_with_errors(2, -32801).await;
    assert_eq!(res.unwrap(), json!({"x": 1}));
    assert_eq!(count, 3);
}

#[tokio::test]
async fn test_content_modified_retries_are_bounded() {
    let (res, count) = request_with_errors(usize::MAX, -32801).await;
    let err = res.unwrap_err();
    assert_eq!(err.downcast_ref::<ResponseError>().unwrap().code, -32801);
    assert_eq!(count, 6);
}

#[tokio::test]
async fn test_other_errors_are_not_retried() {
    let (res, count) = request_with_errors(1, -32603).await;
    let err = res.unwrap_err();
    assert_eq!(err.downcast_ref::<ResponseError>().unwrap().code, -32603);
    assert_eq!(count, 1);
}

#[test]
fn test_spawn_failures_name_the_cause() {
    let message = |command: &str, dir: &str| {
        spawn_backend(
            SupportedFileType::Rust,
            dir,
            Some((command.to_string(), None)),
        )
        .unwrap_err()
        .user_message()
    };
    let root = env!("CARGO_MANIFEST_DIR");
    assert_eq!(
        message("rust-analyzer", "/no/such/root"),
        "rust-analyzer not started: root folder /no/such/root does not exist; Rust features disabled"
    );
    assert_eq!(
        message("sh", &format!("{}/Cargo.toml", root)),
        format!(
            "sh not started: root {}/Cargo.toml is not a folder; Rust features disabled",
            root
        )
    );
    assert_eq!(
        message("no-such-lsp", root),
        "no-such-lsp not found; Rust features disabled"
    );
    // Present, but not executable.
    let message = message(&format!("{}/Cargo.toml", root), root);
    assert!(
        message.contains("could not be started: Permission denied"),
        "{}",
        message
    );
}
