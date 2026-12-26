//! Folds by file and hunk.  Lines are the ones document symbols use: line N of
//! the buffer (1-based) is LSP line N.
use std::fs;

use diff_lsp::folding::folding_ranges;
use diff_lsp::parsers::utils::{Parsable, ParsedDiff};
use diff_lsp::symbols::build_file_indexes;

fn folds(buffer: &str) -> Vec<(u32, u32)> {
    folding_ranges(&ParsedDiff::parse(buffer).unwrap())
        .iter()
        .map(|f| (f.start_line, f.end_line))
        .collect()
}

fn fixture(name: &str) -> String {
    fs::read_to_string(format!("tests/data/{}", name)).unwrap()
}

#[test]
fn test_code_review_server_folds() {
    let folds = folds(&fixture("go_diff.code_review_server_cards"));
    assert_eq!(
        folds[..8],
        [
            (37, 74), // README.md
            (39, 46), // the blank line 47 separates it from the next hunk
            (48, 74),
            (75, 246), // config.go
            (77, 154), // review cards inside
            (156, 246),
            (247, 257), // git_tools/github_notifications.go
            (249, 257),
        ]
    );
    // main.go opens with a card about the file, above its only hunk.
    assert_eq!(folds[8..10], [(258, 279), (266, 279)]);
}

/// One fold per header in the buffer, all of its mapped lines inside, and the
/// blank separators outside of every hunk.
#[test]
fn test_every_section_is_folded() {
    for name in [
        "go_diff.code_review_server",
        "go_diff.code_review_server_cards",
        "go_diff.code_review",
        "full_go_diff.code_review",
        "go_diff.bun_client",
        "rust_diff.bun_client",
    ] {
        let buffer = fixture(name);
        let lines: Vec<&str> = buffer.lines().collect();
        let diff = ParsedDiff::parse(&buffer).unwrap();
        let folds = folds(&buffer);
        let (hunks, files): (Vec<_>, Vec<_>) = folds
            .iter()
            .partition(|(start, _)| lines[*start as usize - 1].starts_with("@@"));

        let headers = lines.iter().filter(|l| l.starts_with("@@")).count();
        assert_eq!(hunks.len(), headers, "{name}");
        assert_eq!(files.len(), diff.filenames.len(), "{name}");
        for key in diff.lines_map.keys() {
            let inside = |(start, end): &&(u32, u32)| (*start..=*end).contains(&key.0);
            assert_eq!(hunks.iter().filter(inside).count(), 1, "{name}:{}", key.0);
            assert_eq!(files.iter().filter(inside).count(), 1, "{name}:{}", key.0);
        }
        for (_, end) in &hunks {
            assert_ne!(lines[*end as usize - 1], "", "{name}:{end}");
        }
        for (file, index) in files.iter().zip(build_file_indexes(&diff)) {
            assert!(file.0 < index.first_input_line, "{name}");
            assert!(file.1 >= index.last_input_line, "{name}");
        }
    }
}

#[test]
fn test_what_ends_a_hunk() {
    let buffer = "\
Root: /x/
Type: my-code-review

modified     a.go

@@ -40,40 +40,40 @@
- one
+ two
\\ No newline at end of file

@@ -60,1 +60,1 @@
  last
    ┌─ bob · 2 days ago
    │ On the last line

    │ of the hunk.
    └─

renamed      b.go
modified     c.go

@@ -1,1 +0,0 @@
- gone

";
    assert_eq!(
        folds(buffer),
        // b.go has nothing to fold
        [(4, 17), (6, 9), (11, 17), (20, 23), (22, 23)]
    );
}

/// Plain git output: a file starts at `diff --git`, not at `---`.
#[test]
fn test_git_diff_folds() {
    let buffer = "\
diff --git a/a.go b/a.go
index 1111111..2222222 100644
--- a/a.go
+++ b/a.go
@@ -1,1 +1,1 @@
-one
+two
@@ -9,1 +9,1 @@
 nine
diff --git a/new.go b/new.go
new file mode 100644
index 0000000..3333333
--- /dev/null
+++ b/new.go
@@ -0,0 +1,1 @@
+new
\\ No newline at end of file
diff --git a/old.go b/moved.go
similarity index 90%
rename from old.go
rename to moved.go
index 1111111..2222222 100644
--- a/old.go
+++ b/moved.go
@@ -1,1 +1,1 @@
-old
+moved
";
    assert_eq!(
        folds(buffer),
        [
            (1, 9),
            (5, 7),
            (8, 9),
            (10, 17),
            (15, 17),
            (18, 27),
            (25, 27)
        ]
    );
    // `diff -u` has no line of its own above `---`.
    let plain = "--- a.go\n+++ a.go\n@@ -1,1 +1,1 @@\n-one\n+two\n";
    assert_eq!(folds(&plain.repeat(2)), [(1, 5), (3, 5), (6, 10), (8, 10)]);
}

#[test]
fn test_malformed_input_does_not_panic() {
    for body in [
        "@@ -1,1 +1,1 @@\n",
        "@@ -1,1 +1,1 @@\n+ x\n",
        "modified a.go\n@@ nope\n+ x\n",
        "@@ -1,2 +1,2 @@\n┌─ open\n│ never closed\n\nmodified a.go\n@@ -1,1 +1,1 @@\n+ x\n",
    ] {
        for (start, end) in folds(&format!("Type: my-code-review\n\n{body}")) {
            assert!(start < end);
        }
    }
}
