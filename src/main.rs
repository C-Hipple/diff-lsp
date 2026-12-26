use std::fs::{File, OpenOptions};
use std::io::{prelude::*, LineWriter};
use std::path::PathBuf;
use std::sync::Mutex;

use chrono::Local;
use expanduser::expanduser;
use log::{info, LevelFilter, Log, Metadata, Record, SetLoggerError};
use tower_lsp::{ClientSocket, LspService, Server};

use diff_lsp::checkout::missing_worktree_message;
use diff_lsp::client_context::Startup;
use diff_lsp::lifecycle::{shutdown_backends, StopSignal};
use diff_lsp::server::{read_initialization_params_from_tempfile, BackendsMap, DiffLsp};
use diff_lsp::utils::{
    get_most_recent_file_in_dirs, init_file_scan_dirs, init_file_source, InitFileSource,
    INIT_FILE_ENV_VAR, INIT_FILE_PREFIX,
};

const LOG_FILE_PATH: &str = "~/.diff-lsp.log";
/// Set to e.g. `debug` or `trace` to raise verbosity (default: `info`).
const LOG_LEVEL_ENV: &str = "DIFF_LSP_LOG";

fn logfile_path() -> Option<PathBuf> {
    match expanduser(LOG_FILE_PATH) {
        Ok(path) => Some(path),
        Err(e) => {
            eprintln!("Couldn't expand log file path {}: {}", LOG_FILE_PATH, e);
            None
        }
    }
}

/// Logs to a file that is opened once at startup. `LineWriter` flushes after
/// every newline, so each record reaches disk promptly without re-opening the
/// file per call.
struct FileLogger {
    file: Mutex<LineWriter<File>>,
}

impl Log for FileLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let formatted_time = Local::now().format("%Y-%m-%d %H:%M:%S");
        // Recover from a poisoned lock rather than dropping logs forever.
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = writeln!(
            file,
            "{} - {} - {}",
            formatted_time,
            record.level(),
            record.args()
        ) {
            eprintln!("Couldn't write to log file: {}", e);
        }
    }

    fn flush(&self) {
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let _ = file.flush();
    }
}

fn level_from_env() -> LevelFilter {
    std::env::var(LOG_LEVEL_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<LevelFilter>().ok())
        .unwrap_or(LevelFilter::Info)
}

pub fn initialize_logger() -> Result<(), SetLoggerError> {
    let Some(path) = logfile_path() else {
        return Ok(());
    };
    let file = match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => file,
        Err(e) => {
            eprintln!("Couldn't open log file: {}", e);
            return Ok(());
        }
    };
    // Leaked once at startup so the logger lives for 'static.
    let logger: &'static FileLogger = Box::leak(Box::new(FileLogger {
        file: Mutex::new(LineWriter::new(file)),
    }));
    log::set_logger(logger).map(|()| log::set_max_level(level_from_env()))
}

#[tokio::main]
async fn main() {
    if let Err(e) = initialize_logger() {
        eprintln!("Failed to initialize logger: {}", e);
        return;
    }

    // Init file: `--init <path>` or a bare positional path (both let a client
    // pin the init params it just wrote instead of racing other sessions for
    // the newest tempfile), then $DIFF_LSP_INIT_FILE, then the newest
    // diff_lsp_* file in the temp dir(s).  Without any of these, the client
    // provides it all over LSP.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut scanned = false;
    let tempfile_path = match init_file_source(&args, std::env::var(INIT_FILE_ENV_VAR).ok()) {
        InitFileSource::Arg(path) | InitFileSource::Env(path) => {
            if !path.is_file() {
                info!("Initialization tempfile {:?} does not exist", path);
                eprintln!("Initialization tempfile {:?} does not exist", path);
                return;
            }
            info!("Using explicit init file {:?}", path);
            path
        }
        InitFileSource::Scan => {
            scanned = true;
            let dirs = init_file_scan_dirs();
            match get_most_recent_file_in_dirs(&dirs, INIT_FILE_PREFIX) {
                Some(path) => path,
                None => {
                    info!(
                        "No initialization tempfile {}* found in {:?}; using the client's root",
                        INIT_FILE_PREFIX, dirs
                    );
                    serve_without_init_file().await;
                    return;
                }
            }
        }
    };

    info!("Looking at tempfile: {:?}", tempfile_path);
    let (cwd, worktree, langs) = match read_initialization_params_from_tempfile(&tempfile_path) {
        Ok(res) => res,
        Err(e) if scanned => {
            info!("Ignoring unreadable {:?}: {}", tempfile_path, e);
            serve_without_init_file().await;
            return;
        }
        Err(e) => {
            eprintln!(
                "Failed to read initialization params from {:?}: {}",
                tempfile_path, e
            );
            return;
        }
    };

    let mut backend_root = cwd.clone();
    let mut worktree_warning = None;
    if let Some(wt) = worktree {
        // The worktree header is usually an absolute path (the
        // code-review-server writes one), but expand ~ and resolve
        // relative values against the root for other clients.
        let expanded_wt = expanduser(&wt).unwrap_or_else(|_| PathBuf::from(&wt));
        let wt_path = if expanded_wt.is_absolute() {
            expanded_wt
        } else {
            std::path::Path::new(&cwd).join(&expanded_wt)
        };
        if wt_path.is_dir() {
            info!("Using worktree at {:?}", wt_path);
            if let Ok(path_str) = wt_path.into_os_string().into_string() {
                backend_root = path_str;
            }
        } else {
            info!(
                "Worktree {:?} does not exist, falling back to root",
                wt_path
            );
            worktree_warning = Some(missing_worktree_message(&wt_path.to_string_lossy(), &cwd));
        }
    }

    // A scanned init file may not be this client's; `initialize` settles that.
    let startup = if scanned {
        Startup::Scanned {
            langs: langs.clone(),
            fetch_dir: cwd.clone(),
        }
    } else {
        Startup::Explicit
    };
    let (diff_lsp_service, socket) = LspService::new(|client| {
        // Backends start in `initialize`, which brings their configuration: only
        // what the init file needs; other languages start lazily on didOpen.
        DiffLsp::new(client, BackendsMap::new(), backend_root.to_string())
            .with_startup(startup)
            .with_startup_languages(langs)
            .with_startup_fetch(cwd)
            .with_startup_warning(worktree_warning)
    });

    info!("Starting server@{:?}", backend_root);
    serve(diff_lsp_service, socket).await;
}

async fn serve_without_init_file() {
    let (service, socket) = LspService::new(|client| {
        DiffLsp::new(client, Default::default(), String::new()).with_startup(Startup::NoInitFile)
    });
    serve(service, socket).await;
}

async fn serve(service: LspService<DiffLsp>, socket: ClientSocket) {
    let backends = service.inner().backends.clone();
    let old_side = service.inner().old_side.clone();
    let stop = StopSignal::default();
    let stdin = stop.reader(tokio::io::stdin());
    let server = Server::new(stdin, tokio::io::stdout(), socket);
    stop.run(server.serve(stop.service(service))).await;
    tokio::join!(shutdown_backends(&backends), old_side.shutdown());
    info!("Goodbye world.");
    log::logger().flush();
    // Returning would wait for tokio's blocking read of stdin, which only ends
    // when the editor closes the pipe.
    std::process::exit(0);
}
