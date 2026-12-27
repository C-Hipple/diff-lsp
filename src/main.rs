use std::fs::{File, OpenOptions};
use std::io::{prelude::*, LineWriter};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::Local;
use expanduser::expanduser;
use log::{info, LevelFilter, Log, Metadata, Record, SetLoggerError};
use tower_lsp::{LspService, Server};

use diff_lsp::checkout::missing_worktree_message;
use diff_lsp::client_context::Startup;
use diff_lsp::lifecycle::{shutdown_backends, StopSignal};
use diff_lsp::server::{read_initialization_params_from_tempfile, BackendsMap, DiffLsp};
use diff_lsp::utils::{
    get_most_recent_file_in_dirs, init_file_scan_dirs, init_file_source, InitFileSource,
    INIT_FILE_ENV_VAR, INIT_FILE_PREFIX,
};
use diff_lsp::SupportedFileType;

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

/// What the init file says about the session.
struct InitFile {
    root: String,
    /// The worktree if there is one, else `root`.
    backend_root: String,
    langs: Vec<SupportedFileType>,
    worktree_warning: Option<String>,
}

impl InitFile {
    fn read(path: &PathBuf) -> anyhow::Result<Self> {
        info!("Looking at tempfile: {:?}", path);
        let (root, worktree, langs) = read_initialization_params_from_tempfile(path)?;
        let mut backend_root = root.clone();
        let mut worktree_warning = None;
        if let Some(wt) = worktree {
            // The worktree header is usually an absolute path (the
            // code-review-server writes one), but expand ~ and resolve
            // relative values against the root for other clients.
            let expanded_wt = expanduser(&wt).unwrap_or_else(|_| PathBuf::from(&wt));
            let wt_path = if expanded_wt.is_absolute() {
                expanded_wt
            } else {
                Path::new(&root).join(&expanded_wt)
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
                worktree_warning =
                    Some(missing_worktree_message(&wt_path.to_string_lossy(), &root));
            }
        }
        Ok(InitFile {
            root,
            backend_root,
            langs,
            worktree_warning,
        })
    }
}

/// The newest init file in the temp dir(s), if there is a readable one.
fn scan_for_init_file() -> Option<InitFile> {
    let dirs = init_file_scan_dirs();
    let Some(path) = get_most_recent_file_in_dirs(&dirs, INIT_FILE_PREFIX) else {
        info!(
            "No initialization tempfile {}* found in {:?}; using the client's root",
            INIT_FILE_PREFIX, dirs
        );
        return None;
    };
    InitFile::read(&path)
        .inspect_err(|e| info!("Ignoring unreadable {:?}: {}", path, e))
        .ok()
}

/// How many messages are handled at once.  Handlers mostly wait for backends,
/// some for one that is starting; tower-lsp's default of 4 would let a few of
/// those block everything else, cancellations included.
const MAX_REQUESTS: usize = 64;

#[tokio::main]
async fn main() {
    if let Err(e) = initialize_logger() {
        eprintln!("Failed to initialize logger: {}", e);
        return;
    }
    let (stdin, stdout) = (tokio::io::stdin(), tokio::io::stdout());

    // Init file: `--init <path>` or a bare positional path (both let a client
    // pin the init params it just wrote instead of racing other sessions for
    // the newest tempfile), then $DIFF_LSP_INIT_FILE, then the newest
    // diff_lsp_* file in the temp dir(s).  Without any of these, the client
    // provides it all over LSP.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (init_file, startup) = match init_file_source(&args, std::env::var(INIT_FILE_ENV_VAR).ok())
    {
        InitFileSource::Arg(path) | InitFileSource::Env(path) => {
            if !path.is_file() {
                info!("Initialization tempfile {:?} does not exist", path);
                eprintln!("Initialization tempfile {:?} does not exist", path);
                return;
            }
            info!("Using explicit init file {:?}", path);
            match InitFile::read(&path) {
                Ok(init_file) => (Some(init_file), Startup::Explicit),
                Err(e) => {
                    eprintln!(
                        "Failed to read initialization params from {:?}: {}",
                        path, e
                    );
                    return;
                }
            }
        }
        InitFileSource::Scan => match scan_for_init_file() {
            Some(init_file) => (Some(init_file), Startup::Scanned),
            None => (None, Startup::NoInitFile),
        },
    };

    let (diff_lsp_service, socket) = LspService::new(|client| {
        // Backends start in `initialize`, which brings their configuration: only
        // what the init file needs; other languages start lazily on didOpen.
        match init_file {
            Some(init) => DiffLsp::new(client, BackendsMap::new(), init.backend_root)
                .with_startup_languages(init.langs)
                .with_startup_fetch(init.root)
                .with_startup_warning(init.worktree_warning),
            None => DiffLsp::new(client, BackendsMap::new(), String::new()),
        }
        .with_startup(startup)
    });

    info!("Starting server");

    let backends = diff_lsp_service.inner().backends.clone();
    let old_side = diff_lsp_service.inner().old_side.clone();
    let stop = StopSignal::default();
    let server = Server::new(stop.reader(stdin), stdout, socket).concurrency_level(MAX_REQUESTS);
    stop.run(server.serve(stop.service(diff_lsp_service))).await;
    tokio::join!(shutdown_backends(&backends), old_side.shutdown());
    info!("Goodbye world.");
    log::logger().flush();
    // Returning would wait for tokio's blocking read of stdin, which only ends
    // when the editor closes the pipe.
    std::process::exit(0);
}
