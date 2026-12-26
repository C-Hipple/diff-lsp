//! Mapping a hover's `range` from the source file to the diff buffer.

use tower_lsp::lsp_types::{Position, Range};

use crate::parsers::utils::{delta_marker_width, InputLineNumber, ParsedDiff, SourceMap};
use crate::reverse_map::{input_line_to_lsp_line, ReverseIndex};

/// The diff-buffer range showing `range` of the source file, for a hover on
/// diff line `lsp_line`, which shows `source_map`.  `None` unless the hovered
/// line is in the range and every line of the range is in the diff.
pub fn map_hover_range(
    diff: &ParsedDiff,
    lsp_line: u32,
    source_map: &SourceMap,
    range: Range,
) -> Option<Range> {
    let hovered = source_map.source_position(Position::new(lsp_line, 0)).line;
    if range.start > range.end || !(range.start.line..=range.end.line).contains(&hovered) {
        return None;
    }
    let single_line = range.start.line == range.end.line;
    let index = if single_line {
        ReverseIndex::default()
    } else {
        ReverseIndex::from_diff(diff)
    };
    let input_line = |line: u32| {
        if line == hovered {
            Some(InputLineNumber(lsp_line))
        } else {
            index.lookup(&source_map.file_name, line.checked_add(1)?)
        }
    };
    let map = |pos: Position| {
        let input = input_line(pos.line)?;
        let (_, diff_line) = diff.lines_map.get(&input)?;
        let width = delta_marker_width(&diff_line.line).unwrap_or(diff.marker_width);
        Some(Position::new(
            input_line_to_lsp_line(input),
            pos.character.saturating_add(width),
        ))
    };
    // Stops at the first line that isn't shown, however long the range is.
    if !(range.start.line..=range.end.line).all(|line| input_line(line).is_some()) {
        return None;
    }
    let mapped = Range::new(map(range.start)?, map(range.end)?);
    (mapped.start <= mapped.end).then_some(mapped)
}
