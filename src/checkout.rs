//! Checks that the files on disk are the ones a diff buffer shows.
//!
//! Backends answer about the files under the server's root.  If that's a
//! different checkout than the diff was made from, the diff's line numbers
//! point at unrelated code, so a line is only looked up if its text is what
//! the file has there.

use std::collections::HashMap;
use std::sync::Arc;

use crate::documents::read_source;
use crate::parsers::utils::{
    delta_marker_width, InputLineNumber, LineType, ParsedDiff, SourceLineNumber, SourceMap,
};
use crate::uri_from_relative_filename;

/// The text of a diff line after its marker, `marker_width` UTF-16 columns wide.
pub(crate) fn without_marker(line: &str, marker_width: u32) -> &str {
    let mut columns = 0;
    for (i, c) in line.char_indices() {
        if columns >= marker_width {
            return &line[i..];
        }
        columns += c.len_utf16() as u32;
    }
    ""
}

/// Whether two lines have the same text.  How much whitespace there is doesn't
/// count: diffs are shown with tabs expanded (delta), and without carriage
/// returns or trailing spaces.
pub(crate) fn same_text(a: &str, b: &str) -> bool {
    a.split_whitespace().eq(b.split_whitespace())
}

/// The file's text as backends are sent it.
fn source_text(root: &str, filename: &str) -> Option<String> {
    read_source(&uri_from_relative_filename(root.to_string(), filename)?)
}

pub(crate) fn source_line<'a>(lines: &[&'a str], number: SourceLineNumber) -> Option<&'a str> {
    lines.get((number.0 as usize).checked_sub(1)?).copied()
}

/// Whether the line `source_map` points at, in the file under `root`, has the
/// text the diff shows.
pub fn line_matches(root: &str, source_map: &SourceMap) -> bool {
    let Some(text) = source_text(root, &source_map.file_name) else {
        return false;
    };
    let lines: Vec<&str> = text.lines().collect();
    source_line(&lines, source_map.source_line).is_some_and(|line| {
        same_text(
            without_marker(&source_map.source_line_text, source_map.marker_width),
            line,
        )
    })
}

/// The diff with every line that isn't in the files under `root` marked as
/// removed, which is what the mappings from source files back to the diff
/// skip.  Only looks at the files `wanted` accepts.
///
/// Lines like `}` or blank ones match all over a file, so they only count if
/// another line of the same run of source lines matches too.
pub fn keep_matching_lines(
    diff: &Arc<ParsedDiff>,
    root: &str,
    wanted: impl Fn(&str) -> bool,
) -> Arc<ParsedDiff> {
    let mut by_file: HashMap<&str, Vec<(InputLineNumber, SourceLineNumber, &str)>> = HashMap::new();
    for (input_line, (filename, line)) in &diff.lines_map {
        if line.line_type != LineType::Removed && wanted(filename) {
            let width = delta_marker_width(&line.line).unwrap_or(diff.marker_width);
            by_file.entry(filename).or_default().push((
                *input_line,
                line.source_line_number,
                without_marker(&line.line, width),
            ));
        }
    }

    let mut stale: Vec<InputLineNumber> = vec![];
    for (filename, mut shown) in by_file {
        shown.sort();
        let text = source_text(root, filename).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        let matches =
            |number, text| source_line(&lines, number).is_some_and(|l| same_text(l, text));

        for run in shown.chunk_by(|a, b| a.1 .0.checked_add(1) == Some(b.1 .0)) {
            let (telling, common): (Vec<_>, Vec<_>) = run
                .iter()
                .partition(|(_, _, text)| text.contains(char::is_alphanumeric));
            let any_match = telling.iter().any(|(_, n, text)| matches(*n, text));
            stale.extend(
                telling
                    .iter()
                    .filter(|(_, n, text)| !matches(*n, text))
                    .chain(common.iter().filter(|(_, n, text)| {
                        !(any_match || telling.is_empty()) || !matches(*n, text)
                    }))
                    .map(|(input_line, _, _)| *input_line),
            );
        }
    }

    let mut diff = Arc::clone(diff);
    if !stale.is_empty() {
        let lines_map = &mut Arc::make_mut(&mut diff).lines_map;
        for input_line in stale {
            if let Some((_, line)) = lines_map.get_mut(&input_line) {
                line.line_type = LineType::Removed;
            }
        }
    }
    diff
}

/// What to tell the user when a line of `filename` isn't what the diff shows.
pub fn mismatch_message(root: &str, filename: &str) -> String {
    format!(
        "{} in {} doesn't match this diff; lines that differ have no results. \
         Is the diff's commit checked out there?",
        filename, root
    )
}

pub fn missing_worktree_message(worktree: &str, root: &str) -> String {
    format!("Worktree {} does not exist; using {}", worktree, root)
}
