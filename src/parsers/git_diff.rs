//! Parser for plain unified diffs: `git diff`, `git show`, `git log -p`,
//! `git format-patch` and `diff -u` output, with nothing added by an editor.
//!
//! Hunk lengths decide what is a diff line, so a removed `-- x` (shown as
//! `--- x`) isn't taken for a file header, nor is text between files taken for
//! a diff line. Combined diffs (`@@@`, shown for merges) name their files but
//! map no lines.

use std::collections::HashMap;

use chrono::Utc;
use log::info;
use std::time::Instant;

use crate::parsers::utils::*;

const DEV_NULL: &str = "/dev/null";

/// The prefixes git puts on the old and new names: the default `a/`, `b/`,
/// those of `diff.mnemonicPrefix` (`i`ndex, `w`ork tree, `c`ommit, `o`bject)
/// and of `git diff --no-index` with it. `-R` swaps each pair.
const PREFIX_PAIRS: [(char, char); 6] = [
    ('a', 'b'),
    ('i', 'w'),
    ('c', 'i'),
    ('c', 'w'),
    ('o', 'w'),
    ('1', '2'),
];

#[derive(Default, Debug, Clone)]
pub struct GitDiff {
    pub filenames: Vec<String>, // relative path, i.e. src/client.rs
    pub lines_map: HashMap<InputLineNumber, (String, DiffLine)>,
    pub total_lines: usize,
    sections: Vec<DiffSection>,
    old_lines: HashMap<InputLineNumber, SourceLineNumber>,
}

impl Parsable for GitDiff {
    /// `None` if `source` has no file section, i.e. isn't a diff.
    fn parse(source: &str) -> Option<ParsedDiff> {
        let start = Instant::now();
        let diff = GitDiff::self_parse(source);
        if diff.filenames.is_empty() {
            return None;
        }
        info!(
            "Parsed GitDiff: {} files, {} mapped lines in {:?}",
            diff.filenames.len(),
            diff.lines_map.len(),
            start.elapsed()
        );
        Some(ParsedDiff {
            headers: HashMap::new(),
            filenames: diff.filenames,
            lines_map: diff.lines_map,
            parsed_at: Utc::now(),
            total_lines: diff.total_lines,
            marker_width: 1,
            sections: diff.sections,
            old_lines: diff.old_lines,
        })
    }
}

/// The lines still to come in the current hunk.
#[derive(Default)]
struct Hunk {
    old_left: u32,
    new_left: u32,
    at_source_line: u32,
    at_old_line: u32,
}

impl Hunk {
    /// Consumes `line` if it belongs to the hunk, returning its type.
    fn take(&mut self, line: &str) -> Option<LineType> {
        let line_type = match line.bytes().next() {
            Some(b'+') => LineType::Added,
            Some(b'-') => LineType::Removed,
            // A blank context line may have lost its marker
            // (diff.suppressBlankEmpty, trimmed trailing whitespace).
            Some(b' ') | None => LineType::Unmodified,
            _ => return None,
        };
        let (old, new) = match line_type {
            LineType::Added => (0, 1),
            LineType::Removed => (1, 0),
            LineType::Unmodified => (1, 1),
        };
        self.old_left = self.old_left.checked_sub(old)?;
        self.new_left = self.new_left.checked_sub(new)?;
        Some(line_type)
    }

    fn is_done(&self) -> bool {
        self.old_left == 0 && self.new_left == 0
    }
}

impl GitDiff {
    fn start_section(&mut self, kind: SectionKind, line_num: u32) {
        let line = InputLineNumber::new(line_num);
        self.sections.push(DiffSection {
            kind,
            start: line,
            end: line,
        });
    }

    fn self_parse(source: &str) -> Self {
        let lines: Vec<&str> = source.lines().collect();
        let mut diff = GitDiff {
            total_lines: lines.len(),
            ..Default::default()
        };

        // From the `diff --git` and `rename to` lines of the current section.
        let mut header_name: Option<String> = None;
        let mut renamed_to: Option<String> = None;
        // The file that hunks belong to.
        let mut current: Option<String> = None;
        let mut hunk = Hunk::default();
        // Whether a git header line already started the current file's section.
        let mut in_git_header = false;

        for (i, line) in lines.iter().copied().enumerate() {
            // Editor lines are 1-indexed, enumerate is 0-indexed.
            let Ok(line_num) = u32::try_from(i + 1) else {
                break;
            };

            // `\ No newline at end of file` is about the line above it.
            if line.starts_with('\\') {
                if let Some(section) = diff.sections.last_mut() {
                    if section.kind == SectionKind::Hunk {
                        section.end = InputLineNumber::new(line_num);
                    }
                }
                continue;
            }

            if let Some(filename) = current.as_ref().filter(|_| !hunk.is_done()) {
                let source_line_number = SourceLineNumber(hunk.at_source_line);
                if let Some(line_type) = hunk.take(line) {
                    if line_type != LineType::Removed {
                        hunk.at_source_line = hunk.at_source_line.saturating_add(1);
                    }
                    if line_type != LineType::Added {
                        diff.old_lines.insert(
                            InputLineNumber::new(line_num),
                            SourceLineNumber(hunk.at_old_line),
                        );
                        hunk.at_old_line = hunk.at_old_line.saturating_add(1);
                    }
                    diff.lines_map.insert(
                        InputLineNumber::new(line_num),
                        (
                            filename.clone(),
                            DiffLine {
                                line_type,
                                line: line.to_string(),
                                source_line_number,
                            },
                        ),
                    );
                    continue;
                }
                // Cut short: whatever this line is, it isn't in the hunk.
                hunk = Hunk::default();
            }

            if let Some(names) = line.strip_prefix("diff --git ") {
                current = None;
                renamed_to = None;
                header_name = name_from_git_header(names);
                in_git_header = true;
                diff.start_section(SectionKind::File, line_num);
                diff.filenames.extend(header_name.clone());
            } else if let Some(name) = line
                .strip_prefix("diff --cc ")
                .or_else(|| line.strip_prefix("diff --combined "))
            {
                current = None;
                renamed_to = None;
                header_name = None;
                diff.filenames.push(unquote(name));
                in_git_header = true;
                diff.start_section(SectionKind::File, line_num);
            } else if let Some(name) = line
                .strip_prefix("rename to ")
                .or_else(|| line.strip_prefix("copy to "))
                .filter(|_| follows_rename_from(&lines[..i]))
            {
                if header_name.take().is_some() {
                    diff.filenames.pop();
                }
                let name = unquote(name);
                diff.filenames.push(name.clone());
                renamed_to = Some(name);
            } else if let Some((old, new)) = file_names_at(&lines[i..]) {
                if !std::mem::take(&mut in_git_header) {
                    diff.start_section(SectionKind::File, line_num);
                }
                let name = renamed_to
                    .take()
                    .unwrap_or_else(|| new_name(old, new, header_name.as_deref()));
                header_name = None;
                if diff.filenames.last() != Some(&name) {
                    diff.filenames.push(name.clone());
                }
                current = Some(name);
            } else if line.starts_with("@@ -") {
                diff.start_section(SectionKind::Hunk, line_num);
                hunk = match parse_header(line) {
                    Some((at_old_line, old_left, at_source_line, new_left)) => Hunk {
                        at_old_line,
                        old_left,
                        new_left,
                        at_source_line,
                    },
                    None => Hunk::default(),
                };
            } else if line.starts_with(|c: char| c.is_alphanumeric()) {
                // `commit ...`, `From ...`, `Only in ...`: past the file.
                current = None;
                in_git_header = false;
            }
        }
        diff
    }
}

/// Whether a `rename to`/`copy to` line after these is part of a file's header
/// rather than prose.
fn follows_rename_from(before: &[&str]) -> bool {
    before
        .last()
        .is_some_and(|l| l.starts_with("rename from ") || l.starts_with("copy from "))
}

/// The old and new names if `lines` starts with the `---` and `+++` lines of a
/// file, which a hunk always follows.
fn file_names_at<'a>(lines: &[&'a str]) -> Option<(&'a str, &'a str)> {
    let [old, new, hunk, ..] = lines else {
        return None;
    };
    if !hunk.starts_with("@@ -") {
        return None;
    }
    Some((old.strip_prefix("--- ")?, new.strip_prefix("+++ ")?))
}

/// The file named by the `---` and `+++` lines: its new name, or the old one
/// if it was deleted. `header_name` is the one from the `diff --git` line.
fn new_name(old: &str, new: &str, header_name: Option<&str>) -> String {
    // git ends a name containing spaces with a tab; diff -u puts the
    // timestamp after one. A tab in a name is quoted.
    let clean = |name: &str| unquote(name.split('\t').next().unwrap_or(name));
    let (old, new) = (clean(old), clean(new));
    if old != DEV_NULL && new != DEV_NULL {
        return strip_prefixes(&old, &new).1.to_string();
    }
    // With one name there's no telling a prefix from a directory: with
    // diff.noprefix, `b/x` is just that. The header has both.
    if let Some(name) = header_name {
        return name.to_string();
    }
    let name = if new == DEV_NULL { &old } else { &new };
    name.strip_prefix("a/")
        .or_else(|| name.strip_prefix("b/"))
        .unwrap_or(name)
        .to_string()
}

/// Strips git's prefixes from an old and a new name. diff.noprefix leaves both
/// names the same, so a directory called `a` or `b` isn't taken for one.
fn strip_prefixes<'a>(old: &'a str, new: &'a str) -> (&'a str, &'a str) {
    let split = |name: &'a str| {
        let (prefix, rest) = name.split_once('/')?;
        let mut chars = prefix.chars();
        Some((chars.next().filter(|_| chars.next().is_none())?, rest))
    };
    match (split(old), split(new)) {
        (Some((p, old_rest)), Some((q, new_rest)))
            if PREFIX_PAIRS.contains(&(p, q)) || PREFIX_PAIRS.contains(&(q, p)) =>
        {
            (old_rest, new_rest)
        }
        _ => (old, new),
    }
}

/// The name in the `a/x b/x` of a `diff --git` line. `None` if the two names
/// differ (a rename, which has its own lines): unquoted spaces then leave the
/// boundary between them ambiguous.
fn name_from_git_header(names: &str) -> Option<String> {
    // The names are equally long, quotes and all.
    let middle = names.len() / 2;
    if names.as_bytes().get(middle) != Some(&b' ') {
        return None;
    }
    let (old, new) = (unquote(&names[..middle]), unquote(&names[middle + 1..]));
    let (old, new) = strip_prefixes(&old, &new);
    (old == new && !new.is_empty()).then(|| new.to_string())
}

/// Undoes git's quoting of names with special characters:
/// `"b/caf\303\251.go"` is `b/café.go`. Other names are returned as they are.
fn unquote(name: &str) -> String {
    let Some(quoted) = name
        .strip_prefix('"')
        .and_then(|name| name.strip_suffix('"'))
    else {
        return name.to_string();
    };
    let mut out = Vec::with_capacity(quoted.len());
    let mut bytes = quoted.bytes().peekable();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        match bytes.next() {
            Some(digit @ b'0'..=b'7') => {
                let mut value = u32::from(digit - b'0');
                for _ in 0..2 {
                    let Some(digit) = bytes.next_if(|b| (b'0'..=b'7').contains(b)) else {
                        break;
                    };
                    value = value * 8 + u32::from(digit - b'0');
                }
                out.push(value as u8);
            }
            Some(b'a') => out.push(0x07),
            Some(b'b') => out.push(0x08),
            Some(b't') => out.push(b'\t'),
            Some(b'n') => out.push(b'\n'),
            Some(b'v') => out.push(0x0b),
            Some(b'f') => out.push(0x0c),
            Some(b'r') => out.push(b'\r'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
