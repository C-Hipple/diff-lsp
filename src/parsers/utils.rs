use crate::parsers::{code_review::CodeReviewDiff, git_diff::GitDiff, magit::MagitDiff};
use crate::SupportedFileType;
use chrono::{DateTime, Utc};
use log::info;
use regex::Regex;
use std::collections::HashMap;
use std::sync::{LazyLock, OnceLock};
use tower_lsp::lsp_types::Position;

use strum_macros::EnumString;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LineType {
    Added,
    Removed,
    Unmodified,
}

impl LineType {
    pub fn from_line(line: &str) -> Self {
        match line.chars().next() {
            // Could technically be bugger if it's a diff and the first char
            // is 1 of these and it's unmodified
            Some('+') => LineType::Added,
            Some('-') => LineType::Removed,
            _ => {
                // support delta wash
                // 70 ⋮    │-     let _ = initialize_logger().unwrap();
                // parses as unmodified
                if line.contains("│-") {
                    LineType::Removed
                } else if line.contains("│+") {
                    LineType::Added
                } else {
                    LineType::Unmodified
                }
            }
        }
    }
}

/// A single line in a diff.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub struct DiffLine {
    pub line_type: LineType,
    pub line: String,
    pub source_line_number: SourceLineNumber,
}

/// Matches `Key: value` header lines at the top of a diff buffer.
pub static HEADER_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\w+):\s+(.+)").unwrap());

// Complex regex to support when the code is added at the start of a file, and we don't have all 4 values
static HUNK_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@@ -(\d+)(,(\d+))? \+(\d+)(,(\d+))? @@").unwrap());

/// Parses a unified-diff hunk header like `@@ -10,3 +12,4 @@` into
/// `(old_start, old_lines, new_start, new_lines)`.  Returns `None` for
/// malformed headers or numbers that don't fit in a `u32`.
pub fn parse_header(header: &str) -> Option<(u32, u32, u32, u32)> {
    let caps = HUNK_HEADER_RE.captures(header)?;
    let num = |idx: usize| -> Option<u32> {
        caps.get(idx)
            .map_or("1", |m| m.as_str())
            .parse::<u32>()
            .ok()
    };
    Some((num(1)?, num(3)?, num(4)?, num(6)?))
}

/// Reprepresents the data of a line in a diff.
#[derive(Debug)]
pub struct SourceMap {
    pub file_name: String,
    pub source_line: SourceLineNumber,
    pub file_type: SupportedFileType,
    pub source_line_type: LineType,
    pub source_line_text: String,
    /// Columns of the diff line taken by its +/-/space marker (see
    /// ParsedDiff::marker_width).
    pub marker_width: u32,
}

impl SourceMap {
    /// The source-file position a position on this diff line points at. The
    /// line comes 0-indexed, as backends count, and the column loses the
    /// marker: clients send the column they see in the diff buffer.
    pub fn source_position(&self, diff_position: Position) -> Position {
        Position {
            line: self.source_line.0.saturating_sub(1),
            character: diff_position.character.saturating_sub(self.marker_width),
        }
    }
}

/// How many columns at the start of each diff line are the +/-/space marker.
/// git and magit put the source right after it ("+foo"). code-review-server
/// renders a marker and a space ("+ foo"), blank lines included ("+ "), so
/// every line of its hunks has a space second and is at least two long,
/// while a git diff's blank lines are the bare marker. Empty lines say
/// nothing: they are blank lines whose marker was stripped, or separators
/// inside a hunk whose length is overstated (see `CodeReviewDiff::parse`).
pub fn infer_marker_width<'a>(lines: impl Iterator<Item = &'a str>) -> u32 {
    let mut saw_line = false;
    for line in lines.filter(|l| !l.is_empty() && delta_marker_width(l).is_none()) {
        if line.as_bytes().get(1) != Some(&b' ') {
            return 1;
        }
        saw_line = true;
    }
    if saw_line {
        2
    } else {
        1
    }
}

/// The marker width of a line from a delta-washed buffer (`70 ⋮    │-foo`):
/// everything through the `│` plus the sign column after it. Such lines carry
/// their own prefix whatever the rest of the buffer looks like, so they're
/// measured one by one; `None` for any other line.
pub fn delta_marker_width(line: &str) -> Option<u32> {
    static DELTA: OnceLock<Regex> = OnceLock::new();
    let delta = DELTA.get_or_init(|| Regex::new(r"^[\s\d]*⋮[\s\d]*│").unwrap());
    let m = delta.find(line)?;
    let prefix = line[..m.end()].encode_utf16().count();
    let sign = line[m.end()..].chars().next().map_or(0, |c| c.len_utf16());
    Some((prefix + sign) as u32)
}

/// The various information headers at the top of diffs which say what the diff
/// was from, how it was generated.
#[derive(EnumString, Hash, PartialEq, std::cmp::Eq, Debug, Clone)]
pub enum DiffHeader {
    Project,
    Root,
    Buffer,
    Type,
    Head,
    Merge,
    Push,
    Draft,
    State,
    /// `<base> ... <head>` branch names of a code review.
    Refs,
}

pub trait Parsable {
    fn parse(source: &str) -> Option<ParsedDiff>;

    // for when I remove the ParsedDiff type
    // fn map_diff_line_to_src(&self, line_num: u32) -> Option<SourceMap>;
}

/// A line of the diff buffer, counted as in LSP positions (see `PositionsMode`).
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InputLineNumber(pub u32);

impl InputLineNumber {
    pub fn new(value: u32) -> Self {
        InputLineNumber(value)
    }
}

/// SourceLineNumber refers to a line number on the source file that the diff is referring to.
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourceLineNumber(pub u32);

impl SourceLineNumber {
    pub fn new(value: u32) -> Self {
        SourceLineNumber(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionKind {
    File,
    Hunk,
}

/// A file section or hunk of the diff buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffSection {
    pub kind: SectionKind,
    /// The file header or `@@` line.
    pub start: InputLineNumber,
    /// The last line that belongs to a hunk without being in `lines_map` (its
    /// header, review comments, no-newline markers).  `start` for files.
    pub end: InputLineNumber,
}

impl DiffSection {
    pub fn new(kind: SectionKind, line_num: u32) -> Self {
        let line = InputLineNumber::new(line_num);
        DiffSection {
            kind,
            start: line,
            end: line,
        }
    }
}

#[allow(dead_code)]
#[derive(Default, Debug, Clone)]
pub struct ParsedDiff {
    pub headers: HashMap<DiffHeader, String>,
    pub filenames: Vec<String>, // relative path, i.e. /src/client.rs
    // maps the line of the actual source file (after teh diff was applied to FileName, DiffLine tuple)
    pub lines_map: HashMap<InputLineNumber, (String, DiffLine)>,
    /// Line numbers in the old version of the file, for the removed and
    /// unmodified lines in `lines_map`.
    pub old_lines: HashMap<InputLineNumber, SourceLineNumber>,
    pub parsed_at: DateTime<Utc>, // used for debugging my server
    pub total_lines: usize,       // temp deubgger
    /// Columns before the source text on each diff line; see
    /// infer_marker_width.
    pub marker_width: u32,
    /// File sections and hunks, in buffer order.
    pub sections: Vec<DiffSection>,
}

impl ParsedDiff {
    pub fn map_diff_line_to_src(&self, line_num: u32) -> Option<SourceMap> {
        if let Some((filename, diff_line)) = self.lines_map.get(&InputLineNumber::new(line_num)) {
            if let Some(file_type) = SupportedFileType::from_filename(filename.to_string()) {
                return Some(SourceMap {
                    file_name: filename.to_owned(),
                    source_line: diff_line.source_line_number,
                    file_type,
                    source_line_type: diff_line.line_type,
                    source_line_text: diff_line.line.clone(),
                    marker_width: delta_marker_width(&diff_line.line).unwrap_or(self.marker_width),
                });
            }
        }
        None
    }
}

/// The kinds of diff buffer that can't be told from their text alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffType {
    /// Both the old (code-review) and new (my-code-review / code-review-server) formats.
    CodeReview,
    MagitStatus,
}

impl DiffType {
    /// The type named by a `Type:` header, a document's `languageId` or
    /// `initializationOptions.diffType`.
    pub fn from_name(name: &str) -> Option<Self> {
        if name.starts_with("code-review") || name.starts_with("my-code-review") {
            Some(DiffType::CodeReview)
        } else if name.starts_with("magit-status") {
            Some(DiffType::MagitStatus)
        } else {
            None
        }
    }
}

impl ParsedDiff {
    /// Parses a diff buffer of the type its `Type:` header names, or of type
    /// `fallback` if it has no such header.  Anything else is read as plain
    /// `git diff` output.
    pub fn parse_as(source: &str, fallback: Option<DiffType>) -> Option<ParsedDiff> {
        let diff_type = match buffer_type(source) {
            Some(name) => DiffType::from_name(name),
            None => fallback,
        };
        match diff_type {
            Some(DiffType::CodeReview) => CodeReviewDiff::parse(source),
            Some(DiffType::MagitStatus) => MagitDiff::parse(source),
            None => {
                let diff = GitDiff::parse(source);
                if diff.is_none() {
                    info!("Warning! Unable to determine buffer type to parse!");
                }
                diff
            }
        }
    }
}

impl Parsable for ParsedDiff {
    fn parse(source: &str) -> Option<ParsedDiff> {
        ParsedDiff::parse_as(source, None)
    }
}

/// The value of the `Type:` line in the header block that starts a diff
/// buffer.  The block runs from the first `Key: value` line, which a title may
/// precede, to a blank line or the first file; a `Type:` further down is
/// content.
fn buffer_type(source: &str) -> Option<&str> {
    source
        .lines()
        .take_while(|line| !is_file_header(line) && !line.starts_with("@@"))
        .skip_while(|line| !HEADER_LINE_RE.is_match(line))
        .take_while(|line| !line.trim().is_empty())
        .find_map(|line| line.strip_prefix("Type:"))
        .map(str::trim)
}

pub fn is_file_header(line: &str) -> bool {
    // git's `new file mode 100644` follows a `diff --git` line and names no file.
    if line.starts_with("new file mode ") || line.starts_with("deleted file mode ") {
        return false;
    }
    // Handle variable whitespace - new code-review-server format uses more spaces
    line.starts_with("modified ")
        || line.starts_with("new file ")
        || line.starts_with("deleted ")
        || line.starts_with("renamed ")
        || line.starts_with("diff --git ")
}
