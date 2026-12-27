//! The filename in a file-section header.
//!
//! Names can hold spaces, and git quotes the ones with special or (by default)
//! non-ASCII bytes: `diff --git "a/\303\251.rs" "b/\303\251.rs"`.

use crate::parsers::utils::is_file_header;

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

/// The relative filename named by a file-section header (`modified   x`,
/// `new file   x`, `deleted   x`, `renamed   x`, `diff --git a/x b/x`), or
/// `None` if `line` isn't one.  A header with no filename (`modified`) yields
/// `""`.
///
/// Hunks are read against the new version of a file, so a rename is named by
/// its new path.  Magit writes `renamed    old -> new`, code-review-server
/// `renamed      new`.
pub(crate) fn file_header_filename(line: &str) -> Option<String> {
    if !is_file_header(line) {
        return None;
    }
    if let Some(files) = line.strip_prefix("diff --git ") {
        return Some(diff_git_filename(files));
    }
    ["modified ", "new file ", "deleted ", "renamed "]
        .iter()
        .find_map(|kind| Some(status_filename(kind, line.strip_prefix(kind)?)))
}

/// The filename in `rest`, the part of a header after its `kind`.
pub(crate) fn status_filename(kind: &str, rest: &str) -> String {
    let name = match rest.rsplit_once(" -> ") {
        Some((_, new)) if kind.trim() == "renamed" => new,
        _ => rest,
    }
    .trim();
    unquote(name)
}

/// The new filename in `files`, the `a/x b/x` part of a `diff --git` header.
pub(crate) fn diff_git_filename(files: &str) -> String {
    let files = files.trim();
    if let Some(name) = name_from_git_header(files) {
        return name;
    }
    let new = new_name(files);
    new.strip_prefix("b/")
        .or_else(|| new.strip_prefix("a/"))
        .unwrap_or(&new)
        .to_string()
}

/// The second of two different names separated by a space, either of which can be
/// quoted.
fn new_name(files: &str) -> String {
    if let Some((_, new)) = quoted_name(files) {
        let new = new.trim_start();
        return quoted_name(new).map_or_else(|| new.to_string(), |(name, _)| name);
    }
    // A name with a `"` in it is always quoted, so the first one opens the
    // second name.
    if let Some((name, _)) = files.find(" \"").and_then(|i| quoted_name(&files[i + 1..])) {
        return name;
    }
    if let Some(i) = files.rfind(" b/") {
        return files[i + 1..].to_string();
    }
    files.split_whitespace().last().unwrap_or("").to_string()
}

/// Strips git's prefixes from an old and a new name. diff.noprefix leaves both
/// names the same, so a directory called `a` or `b` isn't taken for one.
pub(crate) fn strip_prefixes<'a>(old: &'a str, new: &'a str) -> (&'a str, &'a str) {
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
pub(crate) fn name_from_git_header(names: &str) -> Option<String> {
    // The names are equally long, quotes and all.
    let middle = names.len() / 2;
    if names.as_bytes().get(middle) != Some(&b' ') {
        return None;
    }
    let (old, new) = (unquote(&names[..middle]), unquote(&names[middle + 1..]));
    let (old, new) = strip_prefixes(&old, &new);
    (old == new && !new.is_empty()).then(|| new.to_string())
}

/// Undoes git's quoting of names with special characters: `"b/caf\303\251.go"`
/// is `b/café.go`.  Other names are returned as they are.
pub(crate) fn unquote(name: &str) -> String {
    match quoted_name(name) {
        Some((unquoted, "")) => unquoted,
        _ => name.to_string(),
    }
}

/// Decodes the C-style quoted name `s` starts with; also returns what follows
/// it.  `None` if there isn't one or it's malformed.
fn quoted_name(s: &str) -> Option<(String, &str)> {
    let mut bytes = s.strip_prefix('"')?.bytes().enumerate();
    let mut name = vec![];
    loop {
        let (i, byte) = bytes.next()?;
        name.push(match byte {
            b'"' => return Some((String::from_utf8(name).ok()?, &s[i + 2..])),
            b'\\' => match bytes.next()?.1 {
                b'a' => 0x07,
                b'b' => 0x08,
                b't' => b'\t',
                b'n' => b'\n',
                b'v' => 0x0b,
                b'f' => 0x0c,
                b'r' => b'\r',
                escaped @ (b'"' | b'\\') => escaped,
                first @ b'0'..=b'3' => {
                    let mut value = first - b'0';
                    for _ in 0..2 {
                        let digit = bytes.next()?.1;
                        if !(b'0'..=b'7').contains(&digit) {
                            return None;
                        }
                        value = value * 8 + (digit - b'0');
                    }
                    value
                }
                _ => return None,
            },
            byte => byte,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_in_headers() {
        for (header, expected) in [
            ("modified   src/a.rs", "src/a.rs"),
            ("modified     my dir/my file.rs  ", "my dir/my file.rs"),
            ("new file     my file.rs", "my file.rs"),
            ("deleted      my file.rs", "my file.rs"),
            ("modified     a -> b.rs", "a -> b.rs"),
            ("modified     é/ü.rs", "é/ü.rs"),
            (r#"modified     "\303\251 x.rs""#, "é x.rs"),
            (r#"renamed    "\303\251.rs" -> "\303\274.rs""#, "ü.rs"),
            ("renamed    old.rs -> my new.rs", "my new.rs"),
            ("modified ", ""),
            ("diff --git a/x.rs b/x.rs", "x.rs"),
            ("diff --git a/x y b/x y", "x y"),
            ("diff --git a/x b/y.rs b/x b/y.rs", "x b/y.rs"),
            ("diff --git a/é ü.rs b/é ü.rs", "é ü.rs"),
            ("diff --git a/my old.rs b/my new.rs", "my new.rs"),
            ("diff --git my x.rs my x.rs", "my x.rs"),
            ("diff --git x.rs y.rs", "y.rs"),
            // diff.noprefix and diff.mnemonicPrefix
            ("diff --git b/x.rs b/x.rs", "b/x.rs"),
            ("diff --git i/x.rs w/x.rs", "x.rs"),
            (r#"diff --git "a/\303\251.rs" "b/\303\251.rs""#, "é.rs"),
            (r#"diff --git a/old one.rs "b/\303\251 x.rs""#, "é x.rs"),
            (r#"diff --git "a/\303\251.rs" b/new one.rs"#, "new one.rs"),
            (
                r#"diff --git "a/a\"b\\c\t.rs" "b/a\"b\\c\t.rs""#,
                "a\"b\\c\t.rs",
            ),
            ("diff --git ", ""),
        ] {
            assert_eq!(
                file_header_filename(header).as_deref(),
                Some(expected),
                "`{}`",
                header
            );
        }
        assert_eq!(file_header_filename("+modified x.rs"), None);
    }

    #[test]
    fn malformed_quotes_do_not_panic() {
        for name in [
            r#"""#,
            r#""a/\"#,
            r#""a/\3"#,
            r#""a/\3é""#,
            r#""a/\999""#,
            r#""a/\377""#,
            r#""a/x.rs""#,
            r#"a "b"#,
            "é é é",
            "aé b/",
        ] {
            assert!(file_header_filename(&format!("diff --git {}", name)).is_some());
            assert!(file_header_filename(&format!("modified   {}", name)).is_some());
        }
    }
}
