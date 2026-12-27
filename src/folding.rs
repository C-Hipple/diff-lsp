//! `textDocument/foldingRange` for diff buffers: one fold per file section and
//! one per hunk.  Computed from the [`ParsedDiff`] alone, no backend involved.
//!
//! Lines are emitted like every other diff-buffer position we return, see
//! [`input_line_to_lsp_line`].

use tower_lsp::lsp_types::FoldingRange;

use crate::parsers::utils::{InputLineNumber, ParsedDiff, SectionKind};
use crate::reverse_map::input_line_to_lsp_line;

/// The folds of a diff buffer, in buffer order.
///
/// A hunk's fold runs from its `@@` line to its last line, review comments
/// included; a file's from its header to the end of its last hunk.  Sections
/// without anything below their header get no fold.
pub fn folding_ranges(diff: &ParsedDiff) -> Vec<FoldingRange> {
    let mut mapped: Vec<InputLineNumber> = diff.lines_map.keys().copied().collect();
    mapped.sort_unstable();

    let mut folds = Vec::with_capacity(diff.sections.len());
    let mut file_end: Option<InputLineNumber> = None;
    // Backwards, so a file's hunks come before the file itself.
    for section in diff.sections.iter().rev() {
        let end = match section.kind {
            SectionKind::Hunk => {
                // Not recorded while parsing: which blank lines are separators
                // is only known once the whole buffer has been read.
                // What's left of `mapped` ends before the following section.
                let split = mapped.partition_point(|line| *line < section.start);
                let last_line = mapped.last().copied().filter(|l| *l > section.start);
                mapped.truncate(split);
                let end = last_line.map_or(section.end, |last| last.max(section.end));
                file_end = file_end.max(Some(end));
                end
            }
            SectionKind::File => file_end.take().unwrap_or(section.end),
        };
        if end > section.start {
            folds.push(FoldingRange {
                start_line: input_line_to_lsp_line(section.start),
                end_line: input_line_to_lsp_line(end),
                ..Default::default()
            });
        }
    }
    folds.reverse();
    folds
}
