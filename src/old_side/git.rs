//! Finds the commit a diff was made against and reads the old version of its
//! files.  Read-only: nothing is fetched and the checkout isn't touched.

use std::collections::HashMap;
use std::process::Stdio;

use anyhow::{anyhow, Result};
use itertools::Itertools;
use log::{debug, info};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::checkout::{same_text, source_line, without_marker};
use crate::old_side::mapping::{OldDiff, OldFile, OldVersion};
use crate::parsers::utils::{delta_marker_width, DiffHeader, LineType, ParsedDiff};
use crate::SupportedFileType;

/// Runs git in `root` and returns its stdout; an error if it exits non-zero.
/// Killed if the returned future is dropped, so callers can use a timeout.
async fn git(root: &str, args: &[&str], input: &str) -> Result<Vec<u8>> {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        // diff-lsp's own stdin/stdout are the LSP channel.
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let stdin = child.stdin.take();
    let write = async move {
        if let Some(mut stdin) = stdin {
            let _ = stdin.write_all(input.as_bytes()).await;
        }
    };
    let (_, output) = tokio::join!(write, child.wait_with_output());
    let output = output?;
    if !output.status.success() {
        return Err(anyhow!("git {:?} exited with {}", args, output.status));
    }
    Ok(output.stdout)
}

/// Runs git and returns the single object id it prints.
async fn git_oid(root: &str, args: &[&str]) -> Option<String> {
    let out = git(root, args, "").await.ok()?;
    Some(String::from_utf8(out).ok()?.lines().next()?.to_string())
}

async fn resolve_commits(root: &str, names: Vec<String>) -> Vec<String> {
    let mut commits = vec![];
    // The names come from the diff buffer; none may read as an option.
    for name in names.iter().filter(|n| !n.starts_with('-')) {
        let rev = format!("{}^{{commit}}", name);
        if let Some(oid) = git_oid(root, &["rev-parse", "--verify", "--quiet", &rev]).await {
            commits.push(oid);
        }
    }
    commits.into_iter().unique().collect()
}

/// The branches in a `Refs: main ... feature` header.
fn header_refs(diff: &ParsedDiff) -> Option<(&str, &str)> {
    let (base, head) = diff.headers.get(&DiffHeader::Refs)?.split_once(" ... ")?;
    Some((base.trim(), head.trim()))
}

/// Contents of `paths` at `commit`; paths that don't exist there are left out.
async fn read_files(
    root: &str,
    commit: &str,
    paths: &[String],
) -> Result<HashMap<String, Vec<u8>>> {
    let mut files = HashMap::new();
    if paths.is_empty() {
        return Ok(files);
    }
    // `./`: diff paths are taken relative to the root, as for the normal backends.
    let input: String = paths
        .iter()
        .map(|p| format!("{}:./{}\n", commit, p))
        .collect();
    let out = git(root, &["cat-file", "--batch"], &input).await?;
    // Each object is `<oid> <type> <size>\n<contents>\n`, or `<name> missing\n`.
    let mut rest = out.as_slice();
    for path in paths {
        let eol = rest
            .iter()
            .position(|b| *b == b'\n')
            .ok_or_else(|| anyhow!("truncated cat-file output"))?;
        let info = String::from_utf8_lossy(&rest[..eol]).into_owned();
        rest = &rest[eol + 1..];
        if info.ends_with(" missing") {
            continue;
        }
        let (kind, size) = info
            .rsplit_once(' ')
            .and_then(|(head, size)| Some((head.rsplit(' ').next()?, size.parse::<usize>().ok()?)))
            .ok_or_else(|| anyhow!("unexpected cat-file output {:?}", info))?;
        let contents = rest
            .get(..size)
            .ok_or_else(|| anyhow!("truncated cat-file output"))?;
        if kind == "blob" {
            files.insert(path.clone(), contents.to_vec());
        }
        rest = rest.get(size + 1..).unwrap_or_default();
    }
    Ok(files)
}

/// New path -> old path of the files renamed between two commits, or, if they
/// are the same one, in uncommitted changes (staged ones, as git doesn't look
/// at untracked files).  code-review-server's buffers only name the new path.
async fn renames(root: &str, base: &str, head: &str) -> HashMap<String, String> {
    let mut args = vec![
        "diff",
        "--name-status",
        "-z",
        "-M",
        "--diff-filter=R",
        "--relative",
        base,
    ];
    if head != base {
        args.push(head);
    }
    let Ok(out) = git(root, &args, "").await else {
        return HashMap::new();
    };
    let out = String::from_utf8_lossy(&out);
    out.split('\0')
        .tuples()
        .map(|(_status, old, new)| (new.to_string(), old.to_string()))
        .collect()
}

/// Whether every removed and unmodified line the diff shows of `filename` is
/// at its old line number in `text`.
fn text_matches(diff: &ParsedDiff, filename: &str, text: &str) -> bool {
    let lines: Vec<&str> = text.lines().collect();
    diff.old_lines.iter().all(|(input, old)| {
        let Some((_, shown)) = diff
            .lines_map
            .get(input)
            .filter(|(name, _)| name == filename)
        else {
            return true;
        };
        // An empty line has lost its marker, or is a separator (see
        // `CodeReviewDiff::parse`).
        shown.line.is_empty()
            || source_line(&lines, *old).is_some_and(|line| {
                let width = delta_marker_width(&shown.line).unwrap_or(diff.marker_width);
                same_text(line, without_marker(&shown.line, width))
            })
    })
}

/// The old version of each of `filenames`, if `base` is what the diff was made
/// against, else [`OldVersion::Unknown`] for the files that don't match it.
async fn load(
    root: &str,
    diff: &ParsedDiff,
    filenames: &[String],
    base: &str,
    head: &str,
) -> Result<Vec<OldFile>> {
    let mut contents = read_files(root, base, filenames).await?;
    let mut renamed = HashMap::new();
    if filenames.iter().any(|f| !contents.contains_key(f)) {
        renamed = renames(root, base, head).await;
        renamed.retain(|new, _| filenames.contains(new));
        let old_paths: Vec<String> = renamed.values().cloned().collect();
        contents.extend(read_files(root, base, &old_paths).await?);
        // The diff may show what git calls a rename as a deleted and an added
        // file; then the old text belongs to the deleted one.
        renamed.retain(|_, old| {
            let text = contents.get(old).and_then(|b| std::str::from_utf8(b).ok());
            !(filenames.contains(old) && text.is_some_and(|text| text_matches(diff, old, text)))
        });
    }

    let mut files = vec![];
    for new_path in filenames {
        let path = renamed.get(new_path).unwrap_or(new_path);
        let version = match contents.get(path) {
            Some(bytes) => match std::str::from_utf8(bytes) {
                Ok(text) if text_matches(diff, new_path, text) => OldVersion::Text {
                    path: path.clone(),
                    text: text.to_string(),
                },
                _ => OldVersion::Unknown,
            },
            None => {
                let has_old_lines = diff.old_lines.keys().any(|input| {
                    diff.lines_map
                        .get(input)
                        .is_some_and(|(name, l)| name == new_path && !l.line.is_empty())
                });
                if has_old_lines {
                    OldVersion::Unknown
                } else {
                    OldVersion::Absent
                }
            }
        };
        files.push(OldFile {
            new_path: new_path.clone(),
            version,
        });
    }
    Ok(files)
}

/// Finds the base commit of `diff` and reads the old version of its files.
///
/// Candidates are the merge bases of the branches in the `Refs:` header (or
/// origin's default branch) and the PR's head, and HEAD: last with that header,
/// else first, as the diff may be of uncommitted changes.  Local branches may
/// be stale or missing, so a candidate only counts for the files whose removed
/// and unmodified lines it has at the diff's line numbers.  The first that
/// matches every file wins, else the one matching the most.
pub async fn load_old_diff(root: &str, diff: &ParsedDiff) -> Option<OldDiff> {
    let filenames: Vec<String> = diff
        .filenames
        .iter()
        .filter(|f| SupportedFileType::from_filename(f.to_string()).is_some())
        .unique()
        .cloned()
        .collect();
    let has_removed = |f: &OldFile| {
        diff.lines_map
            .values()
            .any(|(name, l)| *name == f.new_path && l.line_type == LineType::Removed)
    };

    let mut base_names = vec![];
    let mut head_names = vec!["HEAD".to_string()];
    let refs = header_refs(diff);
    if let Some((base, head)) = refs {
        base_names.extend([format!("origin/{}", base), base.to_string()]);
        head_names.extend([format!("origin/{}", head), head.to_string()]);
    }
    base_names.extend(
        [
            "origin/HEAD",
            "origin/main",
            "origin/master",
            "main",
            "master",
        ]
        .map(String::from),
    );
    let heads = resolve_commits(root, head_names).await;
    let bases = resolve_commits(root, base_names).await;

    let mut tried = vec![];
    let mut best: Option<(usize, Vec<OldFile>, String)> = None;
    let itself = heads.first().map(|head| (None, head));
    let merge_bases = bases
        .iter()
        .cartesian_product(&heads)
        .map(|(base, head)| (Some(base), head));
    let pairs = itself
        .filter(|_| refs.is_none())
        .into_iter()
        .chain(merge_bases)
        .chain(itself);
    for (base, head) in pairs {
        let commit = match base {
            Some(base) => git_oid(root, &["merge-base", base, head]).await,
            None => Some(head.clone()),
        };
        // The renames depend on the head too.
        let Some(candidate) = commit
            .map(|commit| (commit, head.clone()))
            .filter(|c| !tried.contains(c))
        else {
            continue;
        };
        let commit = candidate.0.clone();
        tried.push(candidate);
        let files = match load(root, diff, &filenames, &commit, head).await {
            Ok(files) => files,
            Err(e) => {
                debug!("Can't read the diff's files at {}: {}", commit, e);
                continue;
            }
        };
        let known = files
            .iter()
            .filter(|f| f.version != OldVersion::Unknown)
            .count();
        let useful = files
            .iter()
            .any(|f| has_removed(f) && matches!(f.version, OldVersion::Text { .. }));
        let complete = known == files.len();
        if useful && best.as_ref().is_none_or(|(n, ..)| known > *n) {
            best = Some((known, files, commit));
        }
        if useful && complete {
            break;
        }
    }

    let Some((known, files, commit)) = best else {
        info!("No base commit in {:?} matches the diff: {:?}", root, tried);
        return None;
    };
    info!(
        "Old side of the diff is {} ({} of {} files match)",
        commit,
        known,
        files.len()
    );
    Some(OldDiff::new(root, diff, files))
}
