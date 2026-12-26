//! `git fetch origin` at startup, against an origin in a temp directory.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use diff_lsp::server::{BackendsMap, DiffLsp};
use diff_lsp::utils::fetch_on_startup;
use serde_json::{json, Value};
use tower_lsp::lsp_types::{ExecuteCommandParams, InitializeParams};
use tower_lsp::{LanguageServer, LspService};

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

/// An origin with one commit, and repos that have it as `origin` but haven't
/// fetched.  Removed on drop.
struct Repos {
    dir: PathBuf,
}

impl Repos {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("diff-lsp-fetch-{}-{}", name, std::process::id()));
        fs::create_dir_all(dir.join("origin")).unwrap();
        git(&dir.join("origin"), &["init", "-q"]);
        git(&dir.join("origin"), &["checkout", "-q", "-b", "trunk"]);
        git(
            &dir.join("origin"),
            &["commit", "-q", "--allow-empty", "-m", "one"],
        );
        Repos { dir }
    }

    fn unfetched(&self, name: &str) -> PathBuf {
        let repo = self.dir.join(name);
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["remote", "add", "origin", "../origin"]);
        repo
    }
}

impl Drop for Repos {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn fetched(repo: &Path) -> bool {
    Command::new("git")
        .current_dir(repo)
        .args(["rev-parse", "-q", "--verify", "refs/remotes/origin/trunk"])
        .output()
        .unwrap()
        .status
        .success()
}

async fn wait_for_fetch(repo: &Path) -> bool {
    for _ in 0..200 {
        if fetched(repo) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// Initializes a server the way `main` sets it up.
async fn start(repo: &Path, options: Option<Value>) -> LspService<DiffLsp> {
    let repo = repo.to_str().unwrap().to_string();
    let (service, _socket) = LspService::new(|client| {
        DiffLsp::new(client, BackendsMap::new(), repo.clone()).with_startup_fetch(repo)
    });
    let params = InitializeParams {
        initialization_options: options,
        ..Default::default()
    };
    service.inner().initialize(params).await.unwrap();
    service
}

#[test]
fn option_defaults_to_true() {
    assert!(fetch_on_startup(None));
    assert!(fetch_on_startup(Some(&json!({"diagnostics": "off"}))));
    assert!(fetch_on_startup(Some(&json!({"fetchOnStartup": true}))));
    assert!(!fetch_on_startup(Some(&json!({"fetchOnStartup": false}))));
    // Invalid values are ignored.
    assert!(fetch_on_startup(Some(&json!({"fetchOnStartup": "no"}))));
    assert!(fetch_on_startup(Some(&json!("fetchOnStartup"))));
}

#[tokio::test]
async fn fetches_on_startup_unless_disabled() {
    let repos = Repos::new("startup");
    let (off, on) = (repos.unfetched("off"), repos.unfetched("on"));
    let _off = start(&off, Some(json!({"fetchOnStartup": false}))).await;
    let _on = start(&on, None).await;
    assert!(wait_for_fetch(&on).await);
    // Started first, so an unwanted fetch would have had as long to finish.
    assert!(!fetched(&off));
}

#[tokio::test]
async fn refresh_fetches_even_when_startup_fetch_is_disabled() {
    let repos = Repos::new("refresh");
    let repo = repos.unfetched("repo");
    let service = start(&repo, Some(json!({"fetchOnStartup": false}))).await;
    let refresh = ExecuteCommandParams {
        command: "refresh".to_string(),
        ..Default::default()
    };
    service.inner().execute_command(refresh).await.unwrap();
    assert!(wait_for_fetch(&repo).await);
}
