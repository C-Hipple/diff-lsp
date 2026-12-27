//! `workspace/symbol` across all backends.

use itertools::Itertools;
use tower_lsp::lsp_types::{Range, SymbolInformation};

/// Joins the backends' results.  Two backends can run the same server on the
/// same project (TypeScript and JavaScript, C and C++), so symbols with the
/// same name and location are only kept once.
pub fn merge_workspace_symbols(
    results: impl IntoIterator<Item = Vec<SymbolInformation>>,
) -> Vec<SymbolInformation> {
    results
        .into_iter()
        .flatten()
        .unique_by(|symbol| {
            let Range { start, end } = symbol.location.range;
            (
                symbol.name.clone(),
                symbol.location.uri.clone(),
                (start.line, start.character, end.line, end.character),
            )
        })
        .collect()
}
