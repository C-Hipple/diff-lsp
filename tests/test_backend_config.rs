// initializationOptions.backends: parsing, answering workspace/configuration, and what
// a backend process started by the server actually receives.
use diff_lsp::backend_config::{
    configuration_result, language_key, lookup_section, BackendConfig, BackendConfigs,
};
use diff_lsp::client::{read_message, ClientForBackendServer};
use diff_lsp::SupportedFileType;
use serde_json::{json, Value};
use strum::IntoEnumIterator;
use tokio::io::{duplex, split, AsyncWriteExt, BufReader};

fn configs(backends: Value) -> BackendConfigs {
    BackendConfigs::from_initialization_options(Some(&json!({ "backends": backends })))
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn test_every_language_has_a_key() {
    let keys: Vec<String> = SupportedFileType::iter().map(language_key).collect();
    assert_eq!(
        keys,
        [
            "rust",
            "go",
            "python",
            "typescript",
            "javascript",
            "c",
            "cpp",
            "java",
            "ruby",
            "haskell"
        ]
    );
    for file_type in SupportedFileType::iter() {
        let mut backends = serde_json::Map::new();
        backends.insert(language_key(file_type), json!({"command": "x"}));
        let config = configs(Value::Object(backends)).get(file_type);
        assert_eq!(config.command.as_deref(), Some("x"));
    }
}

#[test]
fn test_command_line_overrides_and_defaults() {
    let configs = configs(json!({
        "python": {"command": "pyright-langserver", "args": ["--stdio", "with space"]},
        "typescript": {"command": "/opt/tsls"},
        "ruby": {"args": []},
    }));
    let command_line = |ft| configs.get(ft).command_line(ft);
    assert_eq!(
        command_line(SupportedFileType::Python),
        (
            "pyright-langserver".to_string(),
            strings(&["--stdio", "with space"])
        )
    );
    assert_eq!(
        command_line(SupportedFileType::TypeScript),
        ("/opt/tsls".to_string(), strings(&["--stdio"]))
    );
    assert_eq!(
        command_line(SupportedFileType::Ruby),
        ("solargraph".to_string(), vec![])
    );
    assert_eq!(
        command_line(SupportedFileType::Go),
        ("gopls".to_string(), vec![])
    );
}

#[test]
fn test_invalid_values_use_defaults() {
    for options in [
        None,
        Some(json!(null)),
        Some(json!({})),
        Some(json!({"backends": null})),
        Some(json!({"backends": "pyright"})),
        Some(json!({"backends": {"cobol": {"command": "x"}, "go": "gopls", "rust": null}})),
        Some(json!({"backends": {"go": {
            "enabled": "no", "command": "  ", "args": "--stdio", "settings": [1], "cmd": "x"
        }}})),
        Some(json!({"backends": {"go": {
            "enabled": null, "command": null, "args": ["-v", 1],
            "initializationOptions": null, "settings": null
        }}})),
    ] {
        let configs = BackendConfigs::from_initialization_options(options.as_ref());
        for file_type in SupportedFileType::iter() {
            assert_eq!(
                configs.get(file_type),
                BackendConfig::default(),
                "{:?}",
                options
            );
        }
    }
    // One bad field doesn't discard the others.
    let config = configs(json!({"go": {"args": 3, "command": "x", "enabled": false}}))
        .get(SupportedFileType::Go);
    assert_eq!(config.command.as_deref(), Some("x"));
    assert!(config.disabled);
}

#[test]
fn test_rust_settings_double_as_initialization_options() {
    let settings = json!({"rust-analyzer": {"cargo": {"features": "all"}}});
    let configs = configs(json!({
        "rust": {"settings": settings},
        "go": {"settings": {"gopls": {"staticcheck": true}}},
    }));
    let options = |ft| configs.get(ft).initialization_options_for(ft);
    assert_eq!(
        options(SupportedFileType::Rust),
        Some(json!({"cargo": {"features": "all"}}))
    );
    assert_eq!(options(SupportedFileType::Go), None);

    let explicit = BackendConfig {
        initialization_options: Some(json!({"a": 1})),
        settings: Some(settings),
        ..Default::default()
    };
    assert_eq!(
        explicit.initialization_options_for(SupportedFileType::Rust),
        Some(json!({"a": 1}))
    );
}

#[test]
fn test_configuration_sections() {
    let settings = json!({"python": {"analysis": {"typeCheckingMode": "strict"}}, "flag": false});
    let lookup = |section| lookup_section(Some(&settings), section);
    assert_eq!(
        lookup(Some("python.analysis")),
        json!({"typeCheckingMode": "strict"})
    );
    assert_eq!(lookup(Some("flag")), json!(false));
    assert_eq!(lookup(Some("flag.x")), Value::Null);
    assert_eq!(lookup(Some("python.nope.deeper")), Value::Null);
    assert_eq!(lookup(None), settings);
    assert_eq!(lookup(Some("")), settings);
    assert_eq!(lookup_section(None, Some("python")), Value::Null);
    assert_eq!(lookup_section(None, None), Value::Null);

    let params =
        json!({"items": [{"section": "flag"}, {}, {"scopeUri": "file:///x", "section": "gopls"}]});
    assert_eq!(
        configuration_result(Some(&settings), Some(&params)),
        json!([false, settings, null])
    );
    assert_eq!(
        configuration_result(None, Some(&params)),
        json!([null, null, null])
    );
    assert_eq!(configuration_result(Some(&settings), None), json!([]));
}

/// Runs the handshake against a fake backend that asks for its `gopls` section.
/// Returns the `initialize` params, the answer, and what follows `initialized`.
async fn handshake(
    initialization_options: Option<Value>,
    settings: Option<Value>,
) -> (Value, Value, Vec<Value>) {
    let (client_side, backend_side) = duplex(64 * 1024);
    let (cr, cw) = split(client_side);
    let (br, mut bw) = split(backend_side);
    let client = ClientForBackendServer::from_streams("fake".to_string(), cr, cw)
        .with_configuration(initialization_options, settings);
    let backend = tokio::spawn(async move {
        let mut reader = BufReader::new(br);
        let mut messages: Vec<Value> = vec![];
        while let Ok(Some(body)) = read_message(&mut reader).await {
            let msg: Value = serde_json::from_str(&body).unwrap();
            let replies = match msg["method"].as_str() {
                Some("initialize") => vec![
                    json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}}),
                    json!({"jsonrpc": "2.0", "id": 77, "method": "workspace/configuration",
                           "params": {"items": [{"section": "gopls"}]}}),
                ],
                Some("done") => {
                    vec![json!({"jsonrpc": "2.0", "id": msg["id"], "result": null})]
                }
                _ => vec![],
            };
            for reply in replies.iter().map(Value::to_string) {
                let framed = format!("Content-Length: {}\r\n\r\n{}", reply.len(), reply);
                bw.write_all(framed.as_bytes()).await.unwrap();
            }
            let done = msg["method"] == "done";
            messages.push(msg);
            if done {
                break;
            }
        }
        messages
    });
    client.initialize().await.unwrap();
    client.initialized().await;
    client.request("done", json!({})).await.unwrap();
    let messages = backend.await.unwrap();
    let init = messages[0]["params"].clone();
    let answer = messages
        .iter()
        .find(|m| m["id"] == 77 && m.get("method").is_none())
        .unwrap()["result"]
        .clone();
    let notifications = messages
        .into_iter()
        .filter(|m| m.get("id").is_none())
        .collect();
    (init, answer, notifications)
}

#[tokio::test]
async fn test_configured_backend_receives_options_and_settings() {
    let settings = json!({"gopls": {"staticcheck": true}});
    let (init, answer, notifications) =
        handshake(Some(json!({"a": 1})), Some(settings.clone())).await;
    assert_eq!(init["initializationOptions"], json!({"a": 1}));
    assert_eq!(
        init["capabilities"]["workspace"]["configuration"],
        json!(true)
    );
    assert_eq!(answer, json!([{"staticcheck": true}]));
    assert_eq!(notifications.len(), 2);
    assert_eq!(notifications[0]["method"], "initialized");
    assert_eq!(
        notifications[1]["method"],
        "workspace/didChangeConfiguration"
    );
    assert_eq!(notifications[1]["params"], json!({ "settings": settings }));
}

#[tokio::test]
async fn test_unconfigured_backend_is_unchanged() {
    let (init, answer, notifications) = handshake(None, None).await;
    assert_eq!(init.get("initializationOptions"), None);
    assert_eq!(
        init["capabilities"].pointer("/workspace/configuration"),
        None
    );
    assert_eq!(answer, json!([null]));
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0]["method"], "initialized");
}

#[cfg(unix)]
mod server {
    use super::*;
    use diff_lsp::server::DiffLsp;
    use std::path::PathBuf;
    use tower_lsp::lsp_types::{InitializeParams, InitializeResult};
    use tower_lsp::{LanguageServer, LspService};

    /// Records its arguments in `<out>`, waits for the file `<peer>` to exist, then
    /// answers `initialize`.
    const FAKE_BACKEND: &str = r#"
out=$1; peer=$2; shift 2
printf '%s\n' "$@" > "$out.tmp"; mv "$out.tmp" "$out"
i=0
while [ ! -e "$peer" ]; do i=$((i+1)); [ $i -gt 200 ] && exit 1; sleep 0.05; done
body='{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}'
printf 'Content-Length: %s\r\n\r\n%s' "${#body}" "$body"
exec cat >/dev/null
"#;

    /// A fresh directory (with a space in its name) holding the fake backend script.
    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("diff-lsp {} {}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("fake.sh"), FAKE_BACKEND).unwrap();
        dir
    }

    async fn initialize(server: &DiffLsp, backends: Value) -> InitializeResult {
        let params = InitializeParams {
            initialization_options: Some(json!({ "backends": backends })),
            ..Default::default()
        };
        server.initialize(params).await.unwrap()
    }

    // Each fake backend only answers once the other is running, so this also checks
    // that they are initialized concurrently.
    #[tokio::test]
    async fn test_startup_languages_use_the_configuration() {
        let dir = scratch_dir("startup");
        let path = |name: &str| dir.join(name).display().to_string();
        let (service, _socket) = LspService::new(|client| {
            DiffLsp::new(client, Default::default(), dir.display().to_string())
                .with_startup_languages(vec![
                    SupportedFileType::Go,
                    SupportedFileType::Python,
                    SupportedFileType::Ruby,
                    SupportedFileType::Java,
                ])
        });
        let server = service.inner();
        assert!(server.backends.read().await.is_empty());

        initialize(
            server,
            json!({
                "go": {"command": "sh",
                       "args": [path("fake.sh"), path("go"), path("python"), "one arg", ""]},
                "python": {"command": "sh", "args": [path("fake.sh"), path("python"), path("go")]},
                "ruby": {"enabled": false},
                "java": {"command": "diff-lsp-test-definitely-not-a-real-lsp"},
            }),
        )
        .await;

        let backends = server.backends.read().await;
        assert!(backends.contains_key(&SupportedFileType::Go));
        assert!(backends.contains_key(&SupportedFileType::Python));
        assert_eq!(backends.len(), 2);
        assert_eq!(
            std::fs::read_to_string(dir.join("go")).unwrap(),
            "one arg\n\n"
        );
        // A missing binary is a failure; a disabled language isn't.
        assert!(server.backend_failed(SupportedFileType::Java).await);
        assert!(!server.backend_failed(SupportedFileType::Ruby).await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_lazily_started_languages_use_the_configuration() {
        use tower_lsp::lsp_types::{DidOpenTextDocumentParams, TextDocumentItem, Url};

        let dir = scratch_dir("lazy");
        let path = |name: &str| dir.join(name).display().to_string();
        let fixture =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/go_diff.code_review_server");
        let open = || DidOpenTextDocumentParams {
            text_document: TextDocumentItem::new(
                Url::from_file_path(&fixture).unwrap(),
                "diff".to_string(),
                1,
                String::new(),
            ),
        };
        let root = dir.display().to_string();

        let (service, _socket) =
            LspService::new(|client| DiffLsp::new(client, Default::default(), root.clone()));
        let args = [path("fake.sh"), path("go"), path("go")];
        initialize(
            service.inner(),
            json!({"go": {"command": "sh", "args": args}}),
        )
        .await;
        service.inner().did_open(open()).await;
        assert!(service
            .inner()
            .backends
            .read()
            .await
            .contains_key(&SupportedFileType::Go));

        let (service, _socket) =
            LspService::new(|client| DiffLsp::new(client, Default::default(), root.clone()));
        initialize(service.inner(), json!({"go": {"enabled": false}})).await;
        service.inner().did_open(open()).await;
        assert!(service.inner().backends.read().await.is_empty());
        assert!(!service.inner().backend_failed(SupportedFileType::Go).await);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
