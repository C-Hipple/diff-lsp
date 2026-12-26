//! `workspace/symbol` across all backends.

use std::collections::HashSet;

use log::debug;
use serde::Deserialize;
use serde_json::Value;
use tower_lsp::lsp_types::{Location, OneOf, Range, SymbolInformation, WorkspaceSymbol};

/// Reads a backend's `workspace/symbol` result, which holds
/// `SymbolInformation`s or the newer `WorkspaceSymbol`s.  The latter may name a
/// file without a range; those point at the top of the file.  Items that are
/// neither are skipped.
pub fn parse_workspace_symbols(result: Value) -> Vec<SymbolInformation> {
    let Value::Array(items) = result else {
        return vec![];
    };
    items
        .into_iter()
        .filter_map(|item| {
            if let Ok(info) = SymbolInformation::deserialize(&item) {
                return Some(info);
            }
            match serde_json::from_value::<WorkspaceSymbol>(item) {
                Ok(symbol) => Some(to_symbol_information(symbol)),
                Err(e) => {
                    debug!("Skipping malformed workspace symbol: {}", e);
                    None
                }
            }
        })
        .collect()
}

#[allow(deprecated)] // SymbolInformation::deprecated
fn to_symbol_information(symbol: WorkspaceSymbol) -> SymbolInformation {
    SymbolInformation {
        name: symbol.name,
        kind: symbol.kind,
        tags: symbol.tags,
        deprecated: None,
        location: match symbol.location {
            OneOf::Left(location) => location,
            OneOf::Right(file) => Location::new(file.uri, Range::default()),
        },
        container_name: symbol.container_name,
    }
}

/// Joins the backends' results.  Two backends can run the same server on the
/// same project (TypeScript and JavaScript, C and C++), so symbols with the
/// same name and location are only kept once.
pub fn merge_workspace_symbols(
    results: impl IntoIterator<Item = Vec<SymbolInformation>>,
) -> Vec<SymbolInformation> {
    let mut seen = HashSet::new();
    results
        .into_iter()
        .flatten()
        .filter(|symbol| {
            let Range { start, end } = symbol.location.range;
            seen.insert((
                symbol.name.clone(),
                symbol.location.uri.clone(),
                (start.line, start.character, end.line, end.character),
            ))
        })
        .collect()
}
