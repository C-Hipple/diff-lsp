//! Reverse line index: source line -> diff-buffer line, for every file in a diff.
//!
//! Shared by diagnostics, diff locations and document symbols.
//!
//! # Line number conventions
//!
//! * `ParsedDiff::lines_map` keys ([`InputLineNumber`]) are looked up by the
//!   server using the editor's `position.line` *directly* (see
//!   `DiffLsp::get_source_map`).  The reverse direction has to match, so
//!   `InputLineNumber(n)` becomes LSP line `n`.  That conversion lives only in
//!   [`input_line_to_lsp_line`].
//! * [`SourceLineNumber`] is 1-based (from the hunk headers), backend positions
//!   are 0-based.  [`FileIndex::visible`] is keyed by the 0-based backend line;
//!   the lookups taking a source line are 1-based.
//!
//! # What is indexed
//!
//! Added and unmodified lines.  Removed lines aren't in the new file, and their
//! `source_line_number` is that of the line after them.  If a source line shows
//! up more than once (e.g. a file listed under both staged and unstaged changes
//! in magit), the first one in the buffer wins.

use std::collections::{BTreeMap, HashMap};

use crate::parsers::utils::{DiffLine, InputLineNumber, LineType, ParsedDiff, SourceLineNumber};

/// Converts a diff-buffer line number into the LSP line the editor uses for it.
/// See the module docs for why this is the identity.
pub fn input_line_to_lsp_line(input_line: InputLineNumber) -> u32 {
    input_line.0
}

pub fn utf16_len(s: &str) -> u32 {
    s.encode_utf16().count() as u32
}

/// An added or unmodified line of a file inside the diff buffer.
#[derive(Debug, Clone, PartialEq)]
pub struct VisibleLine {
    /// Line in the diff buffer (LSP coordinates, see module docs).
    pub input_line: u32,
    /// Length of the whole diff buffer line (prefix included) in UTF-16 code units.
    pub len: u32,
    pub diff_line: DiffLine,
}

/// The lines of one file of the diff.
#[derive(Debug, Clone, PartialEq)]
pub struct FileIndex {
    /// Relative path, as it appears in the diff.
    pub filename: String,
    /// First diff buffer line belonging to this file (removed lines included).
    pub first_input_line: u32,
    /// Last diff buffer line belonging to this file (removed lines included).
    pub last_input_line: u32,
    /// UTF-16 length of the last diff buffer line of this file.
    pub last_line_len: u32,
    /// 0-based source line (backend coordinates) -> diff buffer line.
    pub visible: BTreeMap<u32, VisibleLine>,
}

impl FileIndex {
    fn get(&self, source_line: u32) -> Option<&VisibleLine> {
        self.visible.get(&source_line.checked_sub(1)?)
    }
}

/// Builds one [`FileIndex`] per file present in `lines_map`, ordered by their
/// position in the diff buffer.
pub fn build_file_indexes(diff: &ParsedDiff) -> Vec<FileIndex> {
    let mut by_file: HashMap<&str, FileIndex> = HashMap::new();

    let mut keys: Vec<_> = diff.lines_map.keys().copied().collect();
    keys.sort();

    for key in keys {
        let (filename, diff_line) = &diff.lines_map[&key];
        let input_line = input_line_to_lsp_line(key);
        let len = utf16_len(&diff_line.line);
        let entry = by_file
            .entry(filename.as_str())
            .or_insert_with(|| FileIndex {
                filename: filename.clone(),
                first_input_line: input_line,
                last_input_line: input_line,
                last_line_len: len,
                visible: BTreeMap::new(),
            });
        // keys are iterated in ascending order
        entry.last_input_line = input_line;
        entry.last_line_len = len;

        let source_line = diff_line.source_line_number.0;
        if matches!(diff_line.line_type, LineType::Added | LineType::Unmodified) && source_line > 0
        {
            entry
                .visible
                .entry(source_line - 1)
                .or_insert_with(|| VisibleLine {
                    input_line,
                    len,
                    diff_line: diff_line.clone(),
                });
        }
    }

    let mut files: Vec<FileIndex> = by_file.into_values().collect();
    files.sort_by_key(|f| f.first_input_line);
    files
}

/// The [`FileIndex`]es of a whole diff.
#[derive(Debug, Clone, Default)]
pub struct LineIndex {
    /// In diff buffer order.
    pub files: Vec<FileIndex>,
    pub marker_width: u32,
}

impl LineIndex {
    pub fn from_diff(diff: &ParsedDiff) -> Self {
        LineIndex {
            files: build_file_indexes(diff),
            marker_width: diff.marker_width,
        }
    }

    /// Number of visible source lines.
    pub fn len(&self) -> usize {
        self.files.iter().map(|f| f.visible.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The diff line showing `source_line` of `filename`, spelled exactly as in
    /// the diff.
    pub fn visible_line(
        &self,
        filename: &str,
        source_line: SourceLineNumber,
    ) -> Option<&VisibleLine> {
        self.files
            .iter()
            .find(|f| f.filename == filename)?
            .get(source_line.0)
    }

    /// The diff-buffer line showing `source_line` (1-based) of `filename`.
    /// Leading `./` and `/` are ignored on both sides, since `filename` usually
    /// comes from a backend's URI.
    pub fn lookup(&self, filename: &str, source_line: u32) -> Option<InputLineNumber> {
        let filename = normalize_filename(filename);
        self.files
            .iter()
            .filter(|f| normalize_filename(&f.filename) == filename)
            .filter_map(|f| f.get(source_line))
            .map(|line| InputLineNumber(line.input_line))
            .min()
    }
}

fn normalize_filename(name: &str) -> &str {
    name.trim_start_matches("./").trim_start_matches('/')
}
