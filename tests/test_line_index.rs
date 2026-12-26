//! What the shared reverse line index includes, and how its two lookups differ.

use diff_lsp::line_index::LineIndex;
use diff_lsp::parsers::utils::{DiffLine, InputLineNumber, LineType, ParsedDiff, SourceLineNumber};
use tower_lsp::lsp_types::Position;

/// `(diff-buffer line, file, type, source line)`
fn diff(lines: &[(u32, &str, LineType, u32)]) -> ParsedDiff {
    let mut diff = ParsedDiff {
        marker_width: 2,
        ..Default::default()
    };
    for (input, file, line_type, source) in lines {
        let line = DiffLine {
            line_type: *line_type,
            line: format!("? {input}"),
            source_line_number: SourceLineNumber(*source),
        };
        diff.lines_map
            .insert(InputLineNumber(*input), (file.to_string(), line));
    }
    diff
}

fn exact(index: &LineIndex, file: &str, source_line: u32) -> Option<u32> {
    index
        .visible_line(file, SourceLineNumber(source_line))
        .map(|line| line.input_line)
}

#[test]
fn removed_lines_only_count_towards_the_file_extent() {
    let index = LineIndex::from_diff(&diff(&[
        (4, "a.rs", LineType::Removed, 7),
        (5, "a.rs", LineType::Added, 7),
        (6, "a.rs", LineType::Unmodified, 8),
        (7, "a.rs", LineType::Removed, 9),
    ]));
    assert_eq!(index.len(), 2);
    assert_eq!(index.lookup("a.rs", 7), Some(InputLineNumber(5)));
    assert_eq!(index.lookup("a.rs", 9), None);
    let file = &index.files[0];
    assert_eq!((file.first_input_line, file.last_input_line), (4, 7));
}

#[test]
fn first_occurrence_of_a_source_line_wins() {
    let index = LineIndex::from_diff(&diff(&[
        (20, "a.rs", LineType::Unmodified, 3),
        (10, "a.rs", LineType::Added, 3),
        (30, "a.rs", LineType::Added, 3),
    ]));
    assert_eq!(index.lookup("a.rs", 3), Some(InputLineNumber(10)));
    assert_eq!(exact(&index, "a.rs", 3), Some(10));
}

#[test]
fn only_lookup_ignores_leading_path_prefixes() {
    let index = LineIndex::from_diff(&diff(&[
        (10, "./a.rs", LineType::Added, 3),
        (20, "a.rs", LineType::Added, 3),
        (21, "a.rs", LineType::Added, 4),
    ]));
    // Both spellings are one file, in buffer order.
    for name in ["a.rs", "./a.rs", "/a.rs"] {
        assert_eq!(index.lookup(name, 3), Some(InputLineNumber(10)));
        assert_eq!(index.lookup(name, 4), Some(InputLineNumber(21)));
    }
    assert_eq!(exact(&index, "a.rs", 3), Some(20));
    assert_eq!(exact(&index, "./a.rs", 3), Some(10));
    assert_eq!(exact(&index, "/a.rs", 3), None);
}

#[test]
fn out_of_range_lines_have_no_position() {
    let index = LineIndex::from_diff(&diff(&[(10, "a.rs", LineType::Added, 1)]));
    assert_eq!(index.lookup("a.rs", 0), None);
    assert_eq!(exact(&index, "a.rs", 0), None);
    assert_eq!(index.map_position("a.rs", Position::new(u32::MAX, 0)), None);
    assert_eq!(
        index.map_position("a.rs", Position::new(0, 4)),
        Some(Position::new(10, 6))
    );
}
