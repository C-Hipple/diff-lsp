//! Which source line, if any, each line of a diff buffer maps to around file
//! headers and the ends of hunks.

use std::fs;

use diff_lsp::parsers::utils::{InputLineNumber, LineType, Parsable, ParsedDiff};
use diff_lsp::reverse_map;
use diff_lsp::server::read_initialization_params_from_tempfile;
use diff_lsp::SupportedFileType;

/// A magit-status buffer captured from Magit 3.3.0: unstaged and staged
/// changes, a rename, files without a final newline, a stash and the log.
const MAGIT_FIXTURE: &str = "tests/data/renames_and_stashes.magit_status";
const REVIEW_FIXTURE: &str = "tests/data/go_diff.code_review_server";

/// `(file, source line, type)` of every mapped line whose text is `text`.
fn mappings(diff: &ParsedDiff, text: &str) -> Vec<(String, u32, LineType)> {
    let mut found: Vec<_> = diff
        .lines_map
        .iter()
        .filter(|(_, (_, line))| line.line == text)
        .collect();
    found.sort_by_key(|(input, _)| **input);
    found
        .into_iter()
        .map(|(_, (file, line))| (file.clone(), line.source_line_number.0, line.line_type))
        .collect()
}

fn mapping(diff: &ParsedDiff, text: &str) -> (String, u32, LineType) {
    let found = mappings(diff, text);
    assert_eq!(found.len(), 1, "mappings of `{}`: {:?}", text, found);
    found.into_iter().next().unwrap()
}

fn review(body: &str) -> ParsedDiff {
    let raw = format!("Root: /tmp/demo/\nType: my-code-review\n\n{}", body);
    ParsedDiff::parse(&raw).unwrap()
}

#[test]
fn magit_rename_maps_to_the_new_file() {
    let diff = ParsedDiff::parse(&fs::read_to_string(MAGIT_FIXTURE).unwrap()).unwrap();
    assert!(diff.filenames.contains(&"src/new.rs".to_string()));
    assert_eq!(
        mapping(&diff, "+pub fn o4_changed() {}"),
        ("src/new.rs".to_string(), 4, LineType::Added)
    );
    // The header and git's `rename from`/`rename to` lines aren't source.
    for text in [
        "renamed    src/old.rs -> src/new.rs",
        "rename from src/old.rs",
        "rename to src/new.rs",
    ] {
        assert_eq!(mappings(&diff, text), vec![], "`{}`", text);
    }
}

#[test]
fn rename_header_filenames() {
    // code-review-server only names the new file; Magit names both. Either
    // can hold spaces.
    for (header, expected) in [
        ("renamed      src/new.rs", "src/new.rs"),
        ("renamed      src/my new.rs", "src/my new.rs"),
        ("renamed    src/old.rs -> src/new.rs", "src/new.rs"),
        ("renamed    src/my old.rs -> src/my new.rs", "src/my new.rs"),
    ] {
        let diff = review(&format!(
            "modified     src/a.rs\n\n@@ -1,1 +1,1 @@\n- a\n+ b\n\n{}\n\n@@ -5,1 +5,1 @@\n- c\n+ d\n",
            header
        ));
        assert_eq!(diff.filenames, vec!["src/a.rs", expected]);
        assert_eq!(
            mapping(&diff, "+ d"),
            (expected.to_string(), 5, LineType::Added)
        );
    }
}

#[test]
fn renamed_file_starts_its_backend() {
    let path = std::env::temp_dir().join(format!("diff-lsp-renamed-{}", std::process::id()));
    fs::write(
        &path,
        "Root: /tmp/demo\nrenamed    src/old.rs -> src/new.rs\n",
    )
    .unwrap();
    let result = read_initialization_params_from_tempfile(&path);
    fs::remove_file(&path).unwrap();
    assert_eq!(result.unwrap().2, vec![SupportedFileType::Rust]);
}

#[test]
fn no_newline_marker_is_not_a_source_line() {
    let diff = ParsedDiff::parse(&fs::read_to_string(MAGIT_FIXTURE).unwrap()).unwrap();
    assert_eq!(mappings(&diff, "\\ No newline at end of file"), vec![]);
    // Both added lines follow the marker of the line they replace.
    assert_eq!(
        mapping(&diff, "+pub fn n2_changed() {}"),
        ("src/nonl.rs".to_string(), 2, LineType::Added)
    );
    assert_eq!(
        mapping(&diff, "+pub fn n3() {}"),
        ("src/nonl.rs".to_string(), 3, LineType::Added)
    );
}

#[test]
fn magit_sections_after_a_hunk_do_not_map() {
    let raw = fs::read_to_string(MAGIT_FIXTURE).unwrap();
    let diff = ParsedDiff::parse(&raw).unwrap();
    for text in [
        "",
        "Staged changes (4)",
        "Stashes (1)",
        "stash@{0} WIP on main: 6b1384f first commit",
    ] {
        assert!(raw.lines().any(|line| line == text));
        assert_eq!(mappings(&diff, text), vec![], "`{}`", text);
    }
    // The hunk's own last line still does.
    assert_eq!(
        mapping(&diff, " pub fn o7() {}"),
        ("src/new.rs".to_string(), 7, LineType::Unmodified)
    );
}

#[test]
fn stripped_blank_context_line_still_maps() {
    // Trailing whitespace is often gone from a blank context line. Inside a
    // hunk it still counts.
    let raw = "Type: magit-status\n\nmodified   src/a.rs\n\
               @@ -1,3 +1,3 @@\n a\n\n-b\n+c\n\nStashes (1)\n";
    let diff = ParsedDiff::parse(raw).unwrap();
    assert_eq!(
        mappings(&diff, ""),
        vec![("src/a.rs".to_string(), 2, LineType::Unmodified)]
    );
    assert_eq!(mapping(&diff, "+c").1, 3);
}

#[test]
fn blank_lines_between_review_hunks_do_not_map() {
    let diff = ParsedDiff::parse(&fs::read_to_string(REVIEW_FIXTURE).unwrap()).unwrap();
    assert_eq!(mappings(&diff, ""), vec![]);
    // README.md's first hunk is +33,7: line 40 isn't in the diff.
    let locations = reverse_map::ReverseIndex::from_diff(&diff);
    assert_eq!(locations.lookup("README.md", 39), Some(InputLineNumber(46)));
    assert_eq!(locations.lookup("README.md", 40), None);
    // Every added or unmodified line is indexed, and nothing else.
    let visible = diff
        .lines_map
        .values()
        .filter(|(_, line)| line.line_type != LineType::Removed)
        .count();
    assert_eq!(locations.len(), visible);
}

#[test]
fn overstated_hunk_length_does_not_map_separators() {
    // Git writes a one-line hunk as `@@ -40 +40 @@`; code-review-server
    // renders that with the start line as the length.
    let diff = review(
        "modified     src/a.rs\n\n@@ -40,40 +40,40 @@ fn f() {\n- a\n+ b\n\n\
         modified     src/b.rs\n\n@@ -7,7 +7,7 @@\n- c\n+ d\n\n",
    );
    assert_eq!(diff.marker_width, 2);
    assert_eq!(mappings(&diff, ""), vec![]);
    assert_eq!(
        mapping(&diff, "+ b"),
        ("src/a.rs".to_string(), 40, LineType::Added)
    );
    assert_eq!(
        mapping(&diff, "+ d"),
        ("src/b.rs".to_string(), 7, LineType::Added)
    );
}

#[test]
fn comment_after_the_last_line_of_a_hunk_does_not_map() {
    let diff = review(
        "modified     src/a.rs\n\n@@ -1,1 +1,2 @@\n  a\n+ b\n\
         \x20   ┌─ bob · 2 days ago\n    │ + looks added\n    └─\n\n\
         @@ -10,1 +11,1 @@\n- c\n+ d\n",
    );
    assert_eq!(diff.lines_map.len(), 4);
    assert_eq!(mapping(&diff, "+ d").1, 11);
}
