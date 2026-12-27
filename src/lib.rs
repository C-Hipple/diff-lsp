use crate::parsers::utils::*;
use regex::Regex;
use url::Url;

use strum_macros::EnumIter;

pub mod backend_config;
pub mod backend_events;
pub mod call_hierarchy;
pub mod checkout;
pub mod client;
pub mod client_context;
pub mod diagnostics;
pub mod documents;
pub mod folding;
pub mod hover;
pub mod lifecycle;
pub mod line_index;
pub mod old_side;
pub mod parsers;
pub mod project_root;
pub mod reverse_map;
pub mod server;
pub mod symbols;
pub mod utils;
pub mod workspace_symbols;

#[derive(Debug, Hash, PartialEq, std::cmp::Eq, Copy, Clone, EnumIter)]
pub enum SupportedFileType {
    Rust,
    Go,
    Python,
    TypeScript,
    JavaScript,
    C,
    Cpp,
    Java,
    Ruby,
    Haskell,
}

impl SupportedFileType {
    pub fn from_extension(extension: String) -> Option<SupportedFileType> {
        match extension.as_str() {
            "rs" => Some(SupportedFileType::Rust),
            "go" => Some(SupportedFileType::Go),
            "py" => Some(SupportedFileType::Python),
            "ts" | "tsx" => Some(SupportedFileType::TypeScript),
            "js" | "jsx" | "mjs" | "cjs" => Some(SupportedFileType::JavaScript),
            "c" | "h" => Some(SupportedFileType::C),
            "cpp" | "cc" | "cxx" | "hpp" | "hxx" | "hh" => Some(SupportedFileType::Cpp),
            "java" => Some(SupportedFileType::Java),
            "rb" => Some(SupportedFileType::Ruby),
            "hs" | "lhs" => Some(SupportedFileType::Haskell),
            _ => None,
        }
    }

    pub fn from_filename(filename: String) -> Option<SupportedFileType> {
        filename
            .rsplit_once('.')
            .map(|(_name, extension)| extension.to_string())
            .and_then(SupportedFileType::from_extension)
    }
}

/// The LSP `languageId` of a source file.
pub fn language_id(file_type: SupportedFileType, path: &str) -> &'static str {
    match file_type {
        SupportedFileType::Rust => "rust",
        SupportedFileType::Go => "go",
        SupportedFileType::Python => "python",
        SupportedFileType::TypeScript if path.ends_with(".tsx") => "typescriptreact",
        SupportedFileType::TypeScript => "typescript",
        SupportedFileType::JavaScript if path.ends_with(".jsx") => "javascriptreact",
        SupportedFileType::JavaScript => "javascript",
        SupportedFileType::C => "c",
        SupportedFileType::Cpp => "cpp",
        SupportedFileType::Java => "java",
        SupportedFileType::Ruby => "ruby",
        SupportedFileType::Haskell => "haskell",
    }
}

pub fn get_lsp_for_file_type(file_type: SupportedFileType) -> (String, Option<String>) {
    // TBH no idea why this is an Option type.  Maybe I should check that these
    // actually exist on the machine running lsp?
    match file_type {
        SupportedFileType::Rust => ("rust-analyzer".to_string(), None),
        SupportedFileType::Go => ("gopls".to_string(), None),
        SupportedFileType::Python => ("pylsp".to_string(), None),
        SupportedFileType::TypeScript => (
            "typescript-language-server".to_string(),
            Some("--stdio".to_string()),
        ),
        SupportedFileType::JavaScript => (
            "typescript-language-server".to_string(),
            Some("--stdio".to_string()),
        ),
        SupportedFileType::C => ("clangd".to_string(), None),
        SupportedFileType::Cpp => ("clangd".to_string(), None),
        SupportedFileType::Java => ("jdtls".to_string(), None),
        SupportedFileType::Ruby => ("solargraph".to_string(), Some("stdio".to_string())),
        SupportedFileType::Haskell => (
            "haskell-language-server-wrapper".to_string(),
            Some("--lsp".to_string()),
        ),
    }
}

/// The `file://` URI of `rel_filename` (a path relative to the project root,
/// as diffs show them).  `None` if the result isn't an absolute path (e.g. a
/// relative root), which `Url::from_file_path` rejects.
pub fn uri_from_relative_filename(project_root: String, rel_filename: &str) -> Option<Url> {
    let path = project_root + "/" + rel_filename;
    let uri = Url::from_file_path(&path).ok();
    if uri.is_none() {
        log::warn!("Can't build a file URI for {:?}", path);
    }
    uri
}
