//! Pure mapping between a diff buffer and the old version of its files.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use itertools::Itertools;
use tower_lsp::lsp_types::{Location, Position, Range, Url};

use crate::parsers::utils::{delta_marker_width, InputLineNumber, LineType, ParsedDiff};
use crate::reverse_map::{input_line_to_lsp_line, relative_path_from_uri, DiffLocationsMode};
use crate::{uri_from_relative_filename, SupportedFileType};

/// The source text of a diff line.  Its marker is ASCII, or measured in UTF-16
/// units (see `delta_marker_width`).
pub(crate) fn strip_marker(marker_width: u32, line: &str) -> &str {
    let mut left = delta_marker_width(line).unwrap_or(marker_width) as usize;
    for (i, c) in line.char_indices() {
        if left == 0 {
            return &line[i..];
        }
        left = left.saturating_sub(c.len_utf16());
    }
    ""
}

/// What a file of the diff was before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OldVersion {
    Text {
        path: String,
        text: String,
    },
    /// The diff adds the file.
    Absent,
    /// No base commit has the file as the diff shows it.
    Unknown,
}

#[derive(Debug, Clone)]
pub struct OldFile {
    pub new_path: String,
    pub version: OldVersion,
}

/// A removed or unmodified line of the diff.
#[derive(Debug)]
struct VisibleLine {
    input: InputLineNumber,
    removed: bool,
}

/// Old version of a file, with what's needed to follow its lines.
#[derive(Debug)]
struct OldText {
    new_path: String,
    text: String,
    /// By old line number (1-based, like the rest).
    visible: BTreeMap<u32, VisibleLine>,
    /// New line numbers of the added lines, sorted.
    added: Vec<u32>,
}

impl OldText {
    fn line(&self, number: u32) -> Option<&str> {
        self.text.lines().nth(number.checked_sub(1)? as usize)
    }

    /// The line number in the new version, or `None` for a removed line.
    fn new_line(&self, old_line: u32) -> Option<u32> {
        if self.visible.get(&old_line).is_some_and(|l| l.removed) {
            return None;
        }
        let removed_before = self
            .visible
            .range(..old_line)
            .filter(|(_, l)| l.removed)
            .count();
        let mut line = old_line.checked_sub(u32::try_from(removed_before).ok()?)?;
        for added in &self.added {
            if *added > line {
                break;
            }
            line = line.checked_add(1)?;
        }
        Some(line)
    }
}

/// A diff whose base commit was found.
#[derive(Debug)]
pub struct OldDiff {
    root: String,
    marker_width: u32,
    files: Vec<OldFile>,
    texts: HashMap<String, OldText>, // by old path
}

impl OldDiff {
    pub fn new(root: &str, diff: &ParsedDiff, files: Vec<OldFile>) -> Self {
        let mut texts = HashMap::new();
        for file in &files {
            let OldVersion::Text { path, text } = &file.version else {
                continue;
            };
            let mut visible = BTreeMap::new();
            let mut added = vec![];
            for (input, (name, line)) in diff.lines_map.iter().sorted_by_key(|(input, _)| **input) {
                if *name != file.new_path {
                    continue;
                }
                if line.line_type == LineType::Added {
                    added.push(line.source_line_number.0);
                } else if let Some(old) = diff.old_lines.get(input) {
                    visible.entry(old.0).or_insert(VisibleLine {
                        input: *input,
                        removed: line.line_type == LineType::Removed,
                    });
                }
            }
            added.sort_unstable();
            texts.insert(
                path.clone(),
                OldText {
                    new_path: file.new_path.clone(),
                    text: text.clone(),
                    visible,
                    added,
                },
            );
        }
        OldDiff {
            root: root.to_string(),
            marker_width: diff.marker_width,
            files,
            texts,
        }
    }

    /// URI of the old version of the diff's `new_path`, if it's known.
    pub fn old_uri(&self, new_path: &str) -> Option<Url> {
        let file = self.files.iter().find(|f| f.new_path == new_path)?;
        match &file.version {
            OldVersion::Text { path, .. } => uri_from_relative_filename(self.root.clone(), path),
            _ => None,
        }
    }

    /// Texts to open in an old-side backend for `file_type`, over the files on
    /// disk.  Paths that didn't exist yet get an empty text.
    pub fn overlays(&self, file_type: SupportedFileType) -> BTreeMap<Url, String> {
        let mut by_path: BTreeMap<&str, &str> = BTreeMap::new();
        for file in &self.files {
            if file.version != OldVersion::Unknown {
                by_path.insert(&file.new_path, "");
            }
        }
        for (path, old) in &self.texts {
            by_path.insert(path, &old.text);
        }
        by_path
            .into_iter()
            .filter(|(path, _)| {
                SupportedFileType::from_filename(path.to_string()) == Some(file_type)
            })
            .filter_map(|(path, text)| {
                let uri = uri_from_relative_filename(self.root.clone(), path)?;
                Some((uri, text.to_string()))
            })
            .collect()
    }

    /// Maps locations from an old-side backend for `file_type`.
    ///
    /// Those in a file it has the old text of become a location in the diff
    /// buffer, if the line is shown there, and one in the file on disk, if
    /// that has the same line; `mode` picks between them as it does for other
    /// results.  Those with neither are dropped, the rest passed through.
    pub fn map_locations(
        &self,
        file_type: SupportedFileType,
        locations: Vec<Location>,
        diff_uri: &Url,
        mode: DiffLocationsMode,
    ) -> Vec<Location> {
        let mut disk = HashMap::new();
        let mut in_diff = vec![];
        let mut in_source = vec![];
        for loc in locations {
            let path = relative_path_from_uri(&self.root, &loc.uri).filter(|path| {
                SupportedFileType::from_filename(path.to_string()) == Some(file_type)
            });
            let Some(old) = path.as_ref().and_then(|p| self.texts.get(p)) else {
                in_source.push(loc);
                continue;
            };
            let diff_range = map_range(loc.range, |pos| self.diff_position(old, pos));
            if let Some(range) = diff_range.filter(|_| mode != DiffLocationsMode::Off) {
                in_diff.push(Location {
                    uri: diff_uri.clone(),
                    range,
                });
                if mode == DiffLocationsMode::Prefer {
                    continue;
                }
            }
            let lines = disk.entry(&old.new_path).or_insert_with(|| {
                std::fs::read_to_string(Path::new(&self.root).join(&old.new_path))
                    .map(|text| text.lines().map(str::to_string).collect::<Vec<_>>())
                    .unwrap_or_default()
            });
            let range = map_range(loc.range, |pos| disk_position(old, lines, pos));
            let uri = uri_from_relative_filename(self.root.clone(), &old.new_path);
            if let (Some(range), Some(uri)) = (range, uri) {
                in_source.push(Location { uri, range });
            }
        }
        in_diff
            .into_iter()
            .chain(in_source)
            .unique_by(key)
            .collect()
    }

    fn diff_position(&self, old: &OldText, pos: Position) -> Option<Position> {
        let line = old.visible.get(&pos.line.checked_add(1)?)?;
        Some(Position {
            line: input_line_to_lsp_line(line.input),
            character: pos.character.saturating_add(self.marker_width),
        })
    }
}

/// Where an old position is in the file on disk, which may be neither side of
/// the diff: `None` unless it has the same line there.
fn disk_position(old: &OldText, disk: &[String], pos: Position) -> Option<Position> {
    let old_line = pos.line.checked_add(1)?;
    let line = old.new_line(old_line)?.checked_sub(1)?;
    let same = disk.get(line as usize)?.trim_end() == old.line(old_line)?.trim_end();
    same.then_some(Position {
        line,
        character: pos.character,
    })
}

/// Maps a range by its start; it's empty if only the end can't be mapped.
fn map_range(range: Range, map: impl Fn(Position) -> Option<Position>) -> Option<Range> {
    let start = map(range.start)?;
    let end = map(range.end).filter(|end| *end >= start).unwrap_or(start);
    Some(Range { start, end })
}

fn key(loc: &Location) -> (Url, u32, u32, u32, u32) {
    let Range { start, end } = loc.range;
    (
        loc.uri.clone(),
        start.line,
        start.character,
        end.line,
        end.character,
    )
}
