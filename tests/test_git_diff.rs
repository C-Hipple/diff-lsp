//! Plain `git diff`-style buffers without a `Type:` header, and how
//! ParsedDiff picks a parser.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use diff_lsp::parsers::utils::{LineType, Parsable, ParsedDiff};
use diff_lsp::server::read_initialization_params_from_tempfile;
use diff_lsp::SupportedFileType;

fn names(diff: &ParsedDiff) -> Vec<&str> {
    diff.filenames.iter().map(String::as_str).collect()
}

/// `(buffer line, file, source line, type)` of every mapped line, in order.
fn mapped(diff: &ParsedDiff) -> Vec<(u32, &str, u32, LineType)> {
    let mut lines: Vec<_> = diff
        .lines_map
        .iter()
        .map(|(n, (f, l))| (n.0, f.as_str(), l.source_line_number.0, l.line_type))
        .collect();
    lines.sort_by_key(|l| l.0);
    lines
}

/// A temp repo, removed on drop.
struct Repo(PathBuf);

impl Repo {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("diff-lsp-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let repo = Repo(dir);
        repo.git(&["init", "-q"]);
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(&self.0)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?}: {:?}", args, out);
        String::from_utf8(out.stdout).unwrap()
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Every added and context line is the source line it maps to, and as many
/// lines are mapped as git's hunk headers count.
fn assert_matches_source(diff: &ParsedDiff, raw: &str, root: &Path) {
    assert_eq!(diff.marker_width, 1);
    for (line, (file, source)) in &diff.lines_map {
        let text = raw.lines().nth(line.0 as usize - 1).unwrap();
        assert_eq!(source.line, text);
        if source.line_type == LineType::Removed {
            assert!(text.starts_with('-'), "{}: {}", line.0, text);
            continue;
        }
        let on_disk = fs::read_to_string(root.join(file)).expect(file);
        let expected = on_disk
            .lines()
            .nth(source.source_line_number.0 as usize - 1)
            .unwrap();
        assert_eq!(text.get(1..).unwrap_or(""), expected, "line {}", line.0);
    }
}

fn changed_repo(name: &str) -> Repo {
    let repo = Repo::new(name);
    let numbered: String = (1..=40).map(|n| format!("line {}\n", n)).collect();
    repo.write("src/main.rs", &numbered);
    repo.write("src/query.hs", "-- drop me\na\n\nb\n-- x\n++ y\nc\n");
    repo.write("b/inner.rs", "one\ntwo\n");
    repo.write("src/old name.rs", &numbered);
    repo.write("gone.rs", "x\ny\n");
    repo.write("café.rs", "one\n");
    repo.write("moved.rs", &numbered.replace("line", "row"));
    repo.write("script.py", "pass\n");
    repo.commit("first");

    repo.write(
        "src/main.rs",
        &numbered
            .replace("line 3\n", "line 3\nnew\n")
            .replace("line 30\n", "line thirty\n"),
    );
    repo.write("src/query.hs", "a\n\nb\n++ z\n++ y\n-- w\nc\n");
    repo.write("b/inner.rs", "one\n2\n");
    repo.write("b/new.rs", "fresh\n");
    fs::remove_file(repo.0.join("src/old name.rs")).unwrap();
    repo.write(
        "src/new name.rs",
        &numbered.replace("line 20\n", "twenty\n"),
    );
    fs::remove_file(repo.0.join("moved.rs")).unwrap();
    repo.write("dir/moved.rs", &numbered.replace("line", "row"));
    fs::remove_file(repo.0.join("gone.rs")).unwrap();
    repo.write("café.rs", "one\ntwo");
    let script = repo.0.join("script.py");
    fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();
    repo.git(&["add", "-A"]);
    repo
}

const CHANGED: [&str; 9] = [
    "b/inner.rs",
    "b/new.rs",
    "café.rs",
    "dir/moved.rs",
    "gone.rs",
    "script.py",
    "src/main.rs",
    "src/new name.rs",
    "src/query.hs",
];

fn assert_changed(raw: &str, repo: &Repo) {
    let diff = ParsedDiff::parse(raw).expect(raw);
    let mut files = names(&diff);
    files.sort();
    assert_eq!(files, CHANGED, "{}", raw);
    assert_matches_source(&diff, raw, &repo.0);
    // As many changed lines as git counts.
    let count = |t| mapped(&diff).iter().filter(|l| l.3 == t).count();
    let stat = repo.git(&["diff", "--cached", "-M", "--numstat"]);
    let sum = |column: usize| -> usize {
        stat.lines()
            .map(|l| l.split('\t').nth(column).unwrap().parse::<usize>().unwrap())
            .sum()
    };
    assert_eq!(count(LineType::Added), sum(0));
    assert_eq!(count(LineType::Removed), sum(1));
}

#[test]
fn git_diff_output_maps_to_the_source() {
    let repo = changed_repo("prefixes");
    let options: [&[&str]; 9] = [
        &[],
        &["-c", "diff.noprefix=true"],
        &["-c", "diff.mnemonicPrefix=true"],
        &["-c", "core.quotePath=false"],
        &["-c", "diff.suppressBlankEmpty=true"],
        &["-c", "diff.context=0"],
        &["-c", "diff.context=100"],
        &["-c", "diff.interHunkContext=30"],
        &["-c", "diff.algorithm=patience"],
    ];
    for option in options {
        for diff in [
            &["diff", "--cached", "-M"][..],
            &["diff", "-M", "HEAD"],
            &["diff", "--cached", "-M", "-U0", "--stat", "-p"],
        ] {
            let raw = repo.git(&[option, diff].concat());
            assert_changed(&raw, &repo);
            assert_changed(&format!("Root: {}\n{}", repo.0.display(), raw), &repo);
        }
    }
}

#[test]
fn commits_map_and_their_messages_do_not() {
    let repo = changed_repo("commits");
    repo.git(&[
        "commit",
        "-q",
        "-m",
        "Second: change\n\nType: code-review\n+ not added\n- not removed\n\nmodified src/fake.rs\n",
    ]);
    let patch = repo.git(&["format-patch", "-M", "-1", "--stdout"]);
    let shown = repo.git(&["show", "-M"]);
    let raw_body = repo.git(&["show", "-M", "--format=%B"]);
    // Undo, so the helper's own numstat is the same change.
    repo.git(&["reset", "-q", "--soft", "HEAD~1"]);
    assert_changed(&patch, &repo);
    assert_changed(&shown, &repo);
    assert_changed(&raw_body, &repo);
}

#[test]
fn hunk_header_in_a_message_does_not_reach_the_next_file() {
    let raw = "Explain\n\n@@ -10,3 +10,3 @@\n\n\
               --- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-old\n+new\n";
    let diff = ParsedDiff::parse(raw).unwrap();
    let lines: Vec<_> = mapped(&diff).iter().map(|l| (l.0, l.2)).collect();
    assert_eq!(lines, [(8, 1), (9, 1)]);
}

#[test]
fn log_restarts_at_each_commit() {
    let repo = Repo::new("log");
    repo.write("a.rs", "one\n");
    repo.commit("one");
    repo.write("a.rs", "one\ntwo\n");
    repo.commit("two");
    repo.write("a.rs", "one\ntwo\nthree\n");
    repo.commit("three\n\n- a list\n+ in the message");
    let raw = repo.git(&["log", "-p"]);
    let diff = ParsedDiff::parse(&raw).unwrap();
    assert_matches_source(&diff, &raw, &repo.0);
    let lines: Vec<_> = mapped(&diff).iter().map(|l| (l.2, l.3)).collect();
    let (add, keep) = (LineType::Added, LineType::Unmodified);
    assert_eq!(
        lines,
        [
            (1, keep),
            (2, keep),
            (3, add),
            (1, keep),
            (2, add),
            (1, add)
        ]
    );
}

#[test]
fn combined_diffs_are_not_mapped() {
    let repo = Repo::new("merge");
    repo.write("a.rs", "one\ntwo\nthree\n");
    repo.commit("base");
    repo.git(&["checkout", "-q", "-b", "side"]);
    repo.write("a.rs", "one\nside\nthree\n");
    repo.commit("side");
    repo.git(&["checkout", "-q", "-"]);
    repo.write("a.rs", "one\nmain\nthree\n");
    repo.commit("main");
    let merge = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["merge", "side"])
        .current_dir(&repo.0)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(!merge.status.success());
    let raw = repo.git(&["diff"]);
    assert!(raw.contains("\n@@@ "), "{}", raw);
    let diff = ParsedDiff::parse(&raw).unwrap();
    assert_eq!(names(&diff), ["a.rs"]);
    assert_eq!(mapped(&diff), []);
}

#[test]
fn dashes_and_pluses_in_a_hunk_are_source() {
    let raw = "\
diff --git a/q.hs b/q.hs
index 1111111..2222222 100644
--- a/q.hs
+++ b/q.hs
@@ -1,3 +1,3 @@
 a
--- old
+++ new
 b
@@ -9 +9 @@
--- c
+++ c
";
    let diff = ParsedDiff::parse(raw).unwrap();
    assert_eq!(names(&diff), ["q.hs"]);
    assert_eq!(
        mapped(&diff),
        [
            (6, "q.hs", 1, LineType::Unmodified),
            (7, "q.hs", 2, LineType::Removed),
            (8, "q.hs", 2, LineType::Added),
            (9, "q.hs", 3, LineType::Unmodified),
            (11, "q.hs", 9, LineType::Removed),
            (12, "q.hs", 9, LineType::Added),
        ]
    );
}

#[test]
fn diff_u_output() {
    let raw = "\
diff -ru a/my file.rs b/my file.rs
--- a/my file.rs\t2024-01-01 00:00:00.000000000 +0000
+++ b/my file.rs\t2024-01-02 00:00:00.000000000 +0000
@@ -4 +4,2 @@
 fn a() {}
+fn b() {}
\\ No newline at end of file
Only in b: other.rs
--- x.rs
+++ x.rs
@@ -1 +1 @@
-a
+b
";
    let diff = ParsedDiff::parse(raw).unwrap();
    assert_eq!(
        mapped(&diff),
        [
            (5, "my file.rs", 4, LineType::Unmodified),
            (6, "my file.rs", 5, LineType::Added),
            (12, "x.rs", 1, LineType::Removed),
            (13, "x.rs", 1, LineType::Added),
        ]
    );
}

#[test]
fn text_that_is_not_a_diff_is_none() {
    for text in [
        "",
        "hello\n",
        "Root: /tmp/x\n\nSome notes: about diff --git\n- a\n+ b\n",
        "diff --git is a flag\n--- a\n+++ b\n",
        "@@ -1 +1 @@\n-a\n+b\n",
        "rename to x.rs\n",
        "a\n---\nb\n",
        "commit 1234\nAuthor: x\n\n    Type: code-review\n",
    ] {
        assert!(ParsedDiff::parse(text).is_none(), "{:?}", text);
    }
}

#[test]
fn malformed_diffs_do_not_panic() {
    for text in [
        "--- a/x.rs\n+++ b/x.rs\n@@ -1,9 +99999999999,9 @@\n+a\n",
        "--- a/x.rs\n+++ b/x.rs\n@@ -1,9 +4294967295,9 @@\n+a\n+b\n",
        "--- a/x.rs\n+++ b/x.rs\n@@ -1,9 +1,9 @@\n+a\n@@ -3 +3 @@\n+é\n",
        "--- \n+++ \n@@ -1 +1 @@\n+a\n",
        "diff --git é é\ndiff --git \" \"\ndiff --git \"\\ \"\\\n",
        "diff --git \"a/\\3\" \"b/\\3\"\ndiff --git  \n",
    ] {
        ParsedDiff::parse(text);
    }
}

#[test]
fn only_the_header_block_picks_the_parser() {
    // Read as a code-review buffer, this indented hunk has two-column markers.
    let magit = "Project: magit: x\nRoot: /tmp/x\nBuffer: x\nType: magit-status\n\
                 Head:     main x\n\nUnstaged changes (1)\nmodified   t.rs\n@@ -1,1 +1,2 @@\n     \
                 a\n+    // Type: code-review\n";
    let diff = ParsedDiff::parse(magit).unwrap();
    assert_eq!(diff.marker_width, 1);
    let lines: Vec<u32> = mapped(&diff).iter().map(|l| l.0).collect();
    assert_eq!(lines, [10, 11]);

    // The same in a plain diff.
    let plain = "diff --git a/t.md b/t.md\n--- a/t.md\n+++ b/t.md\n@@ -1 +1,2 @@\n x\n\
                 +Type: my-code-review\n";
    assert_eq!(mapped(&ParsedDiff::parse(plain).unwrap()).len(), 2);

    // A review whose description mentions another type is still a review.
    let review = "Root: /tmp/x\nType: my-code-review\n#1: t\n\nDescription\nType: magit-status\n\n\
                  modified     t.rs\n\n@@ -1,1 +1,2 @@\n  a\n    ┌─ bob\n    │ hi\n    └─\n+ b\n";
    let diff = ParsedDiff::parse(review).unwrap();
    assert_eq!(diff.marker_width, 2);
    let lines: Vec<u32> = mapped(&diff).iter().map(|l| l.0).collect();
    assert_eq!(lines, [11, 15]);
}

#[test]
fn a_title_or_empty_value_may_precede_the_type() {
    let body = "modified   t.rs\n@@ -1,1 +1,1 @@\n+ a\n";
    for header in [
        "Type: code-review\n",
        "Review of a PR\n\nRoot: /tmp/x\nType: my-code-review\n",
        "\nRoot: /tmp/x\nWorktree:\nType:   \tcode-review\n\n",
        "Root: /tmp/x\r\nType: code-review\r\n",
    ] {
        let diff = ParsedDiff::parse(&format!("{}{}", header, body)).expect(header);
        assert_eq!(diff.marker_width, 2, "{:?}", header);
    }
}

/// `new file mode 100644` once read as a file section named `100644`, in
/// code-review buffers holding raw git output too.
#[test]
fn file_mode_lines_name_no_file() {
    let raw = "\
diff --git a/new.rs b/new.rs
new file mode 100644
index 0000000..1111111
--- /dev/null
+++ b/new.rs
@@ -0,0 +1,2 @@
+a
+b
diff --git a/gone.go b/gone.go
deleted file mode 100755
index 1111111..0000000
--- a/gone.go
+++ /dev/null
@@ -1 +0,0 @@
-x
";
    let expected = [
        ("new.rs", 1, LineType::Added),
        ("new.rs", 2, LineType::Added),
        ("gone.go", 0, LineType::Removed),
    ];
    for header in ["", "Root: /tmp/x\n", "Root: /tmp/x\nType: code-review\n"] {
        let buffer = format!("{}{}", header, raw);
        let diff = ParsedDiff::parse(&buffer).unwrap();
        assert_eq!(names(&diff), ["new.rs", "gone.go"], "{:?}", header);
        let lines: Vec<_> = mapped(&diff).iter().map(|l| (l.1, l.2, l.3)).collect();
        assert_eq!(lines, expected, "{:?}", header);
    }

    let path = std::env::temp_dir().join(format!("diff-lsp-modes-{}", std::process::id()));
    fs::write(&path, format!("Root: /tmp/x\n{}", raw)).unwrap();
    let params = read_initialization_params_from_tempfile(&path);
    fs::remove_file(&path).unwrap();
    let mut languages = params.unwrap().2;
    languages.sort_by_key(|l| format!("{:?}", l));
    assert_eq!(languages, [SupportedFileType::Go, SupportedFileType::Rust]);
}
