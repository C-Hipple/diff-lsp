# diff-lsp

Middleware Language server parsing diffs

Acts as a server from your editor's point-of-view, and as a client to your "backend" LSPs (such as rust-analyzer or gopls).


Editor -> diff-lsp -> [rust-analyzer, gopls, pylsp, etc]

Allows your editor to use the following lsp capabilities in diffs
- Hover
- Jump Definition
- Find References
- Jump to type definition
- Jump to implementation
- Call hierarchy (incoming and outgoing calls)
- Workspace symbols, from all running backends
- Folding by file and by hunk
- Document symbols (imenu, breadcrumb / headerline)
- Diagnostics: errors/warnings from your backend LSPs shown on the diff lines (see below).

![Finding references in code review](docs/source/images/diff-lsp-references.png)

Finding the references for a code-review by calling out to rust-analyzer.

`diff-lsp` mostly follows the standard language-server protocol, so you can configure your clients to use this LSP server.  However, diff-lsp typically works on ephemeral buffers (such as git-status or code reviews), and LSP is a file-based protocol.  This means that for usage in these buffers, some client modifications are required.  See [Using a standard LSP client](#using-a-standard-lsp-client) for what a client has to send.


See [Documentation](https://diff-lsp.readthedocs.io/en/latest/) for full docs

## Quickstart


### Emacs

See [diff-lsp.el](https://www.github.com/C-Hipple/diff-lsp.el) for configuring & running with emacs.

diff-lsp.el can manage diff-lsp for the following modes:
* magit status 
* [code-review-server emacs client](https://www.github.com/C-Hipple/code-review-server)
* [code-review](https://www.github.com/C-Hipple/code-review)

## Supported diffs

The `Type:` line in the header block at the top of the buffer (`code-review`, `my-code-review` or `magit-status`) says how to read it. Without one, the buffer is read as a plain unified diff: the output of `git diff`, `git show`, `git log -p`, `git format-patch` or `diff -u`. The init file for such a diff only needs a `Root:` line above it. Paths are taken relative to the root, so use git's default or `mnemonicPrefix` prefixes, or `noprefix`, but not custom ones or `git diff --relative` from a subdirectory. Combined diffs of merges (`@@@`) aren't mapped.

## Diagnostics

diff-lsp collects the `textDocument/publishDiagnostics` notifications sent by the backend LSPs for the files in your diff and re-publishes them on the matching lines of the diff buffer, so lsp-mode/flycheck (or any LSP client) shows them right in magit-status or your code review.

By default only diagnostics that start on an **added (`+`) line** are shown: the new problems introduced by the change. Configure this with `initializationOptions`:

```jsonc
{"diagnostics": "added"}    // default: only added lines
{"diagnostics": "visible"}  // added and unmodified context lines
{"diagnostics": "off"}      // never publish diagnostics to diff buffers
```

In Emacs with lsp-mode, for example: `(lsp-register-client (make-lsp-client ... :initialization-options '(:diagnostics "visible")))`.

Each message is prefixed with the source file and line (`config.go:22: ...`) since a diff buffer covers many files. Ranges are shifted past the diff marker and multi-line ranges are cut off at the end of the diff line.

Diagnostics are delivered as the backends publish them (e.g. right after rust-analyzer finishes `cargo check`), and re-sent when a diff buffer is opened or refreshed.

## Source file changes

Backends are told about the source files in your open diff buffers. When a diff buffer is opened again, or on the `refresh` command, files that changed on disk since (e.g. the worktree got new commits) are sent to them again and reported as saved, which also re-runs checks such as `cargo check`. A file is closed in its backend once no open diff buffer shows it.

## Diff locations (staying in the review)

For **Find References**, **Jump Definition**, **Jump to type definition** and **Jump to implementation**, backend LSPs return locations in real source files.  When a returned location falls on a line that is visible in the diff (an added or unmodified line of a hunk for that file), diff-lsp also returns the matching location *inside the diff buffer* (the diff buffer's own URI, the diff line, and the column shifted past the `+`/`-`/space marker, using the same marker width as the request mapping — 2 columns for code-review-server buffers).  This lets "find references" during a code review jump around the review instead of opening files.

Configure it with `initializationOptions` from your editor:

```json
{ "diffLocations": "both" }
```

| value    | behaviour |
|----------|-----------|
| `both` (default) | Diff locations first, then all source locations (deduplicated). |
| `prefer` | Each source location visible in the diff is replaced by its diff location; others are kept. |
| `off`    | Only the backend's source locations are returned. |

Locations outside the project root (std lib, dependencies) and lines that are not shown in the diff (including removed lines) are returned as plain source locations.

Call hierarchy items and workspace symbols always point at the source files, whatever this is set to.
## Removed lines

Removed (`-`) lines aren't in the files your backends see, so by default hover, definition, type definition and references return nothing on them. To have them answered from the old version of the files:

```json
{ "removedLines": "base" }
```

| value    | behaviour |
|----------|-----------|
| `off` (default) | Nothing is returned on removed lines. |
| `base`   | They are looked up in the files as of the commit the diff was made against. |

This costs a **second backend process per language**, started by the first request on a removed line of that language. That request may take some seconds, and return nothing if the project is still loading after about 8. The second backend gets the base text of the diff's files (from `git`, no fetch or checkout) in memory, on top of the files on disk. Its diagnostics are ignored.

The base commit is the merge base of the PR's branches (the `Refs:` header) or of `HEAD` and origin's default branch. It's only used for the files whose removed and unmodified lines it has at the diff's line numbers. If there are none, e.g. because the branches haven't been fetched, nothing is returned.

Locations that come back are never old line numbers:

- a removed line is returned as its line in the diff buffer (or left out with `"diffLocations": "off"`);
- another line of a file in the diff is returned in the diff buffer if it's shown there, and at its current line in the file on disk, as `diffLocations` says. It's left out if the file on disk doesn't have that line there;
- locations in files that aren't in the diff are returned unchanged.

## Backend startup

Backend LSPs are started for the languages found in the initialization file. If a later diff contains a new language, its backend is started on demand when the buffer is opened; no restart needed.

If a backend binary is missing (e.g. `pylsp` isn't installed) or fails to initialize, diff-lsp keeps running without it and shows a warning such as `pylsp not found; Python features disabled`. It doesn't retry that backend for the rest of the session.

If a running backend crashes, diff-lsp says so with a warning and restarts it the next time it's needed, reopening the source files of the open diffs. A backend that keeps crashing is disabled after 3 restarts (a crash after 10 minutes of running starts the count again).

When the editor sends `exit` or closes stdin, diff-lsp asks its backends to shut down, kills any that don't within 2 seconds, and exits.

Hover, definition, type definition and references return an empty result (not an error) on lines that don't map to source, like headers, comments and blank lines.
Hover, definition, type definition, implementation, call hierarchy and references return an empty result (not an error) on lines that don't map to source, like headers, comments and blank lines.

## Git fetch

diff-lsp runs `git fetch origin` in the background, which updates your remote-tracking branches (never your checkout) and needs network access to `origin`:

- once at startup, in `Root:`. Turn this off with `initializationOptions`: `{"fetchOnStartup": false}` (default `true`).
- on the `refresh` command (`workspace/executeCommand`), after re-reading the open diff buffers, and on the `fetch` command, which waits for it to finish. The option doesn't affect these. They run in the worktree if there is one, otherwise in `Root:`.

A failed fetch doesn't affect anything else.
## Backend configuration

Each language's backend can be configured under `backends` in `initializationOptions`. The keys are `rust`, `go`, `python`, `typescript`, `javascript`, `c`, `cpp`, `java`, `ruby` and `haskell`:

```json
{
  "backends": {
    "python": {
      "command": "pyright-langserver",
      "args": ["--stdio"],
      "settings": { "python": { "analysis": { "typeCheckingMode": "strict" } } }
    },
    "go": { "settings": { "gopls": { "staticcheck": true } } },
    "rust": { "settings": { "rust-analyzer": { "cargo": { "features": "all" } } } },
    "ruby": { "enabled": false }
  }
}
```

| option | meaning |
|--------|---------|
| `command` | Program to run: a name on `PATH` or an absolute path (`~` is expanded). |
| `args` | Array of arguments. Replaces the default ones, so set it along with `command` when switching to a different server. |
| `initializationOptions` | Sent to the backend as is when it starts. |
| `settings` | The backend's settings as a nested object, including the server's own section name (`gopls`, `rust-analyzer`, `python`, `pylsp`, ...). |
| `enabled` | `false` never starts a backend for the language. |

Options that aren't set keep their defaults; unknown or invalid ones are logged and ignored. `rust-analyzer`'s settings are also sent as its `initializationOptions` unless you set those yourself. Each language has one backend, so for example pyright and ruff can't run side by side.
## Hover format, progress and messages

These follow what your editor declares in its LSP client capabilities; there is nothing to configure.

- **Hover**: backends are asked for markdown, or for whatever `textDocument.hover.contentFormat` your editor declares (e.g. only `plaintext`).
- **Progress**: if your editor declares `window.workDoneProgress`, the backends' progress (`rust-analyzer: Indexing`, ...) is forwarded, so you can tell "still indexing" from "no result". It can't be cancelled from the editor.
- **Messages**: `window/showMessage` from a backend is shown prefixed with the backend's name. `window/logMessage` is only written to `~/.diff-lsp.log`.

## Using a standard LSP client

A client that follows the LSP spec needs no initialization file. Set `positions` to `"lsp"`:

```json
{ "positions": "lsp", "diffType": "code-review" }
```

- The project root is `rootUri` (else the first workspace folder, else `rootPath`). To use a worktree, make it the root.
- The diff is the text sent in `textDocument/didOpen`, kept up to date by full-text `didChange`. The document doesn't have to be a file.
- Backends start on demand for the languages in the diff.
- `diffType` (`"code-review"`, `"my-code-review"` or `"magit-status"`) says how to read text that has no `Type:` header. The document's `languageId` can be one of these instead, and wins over the option.

| `positions` | behaviour |
|-------------|-----------|
| `legacy` (default) | Line numbers in requests and results are 1-based lines of the initialization file, headers included. |
| `lsp` | Line numbers are 0-based lines of the document text the client sent, as the spec says. The document's file is never read, and an initialization file that wasn't named explicitly is ignored. An explicit one still sets the root. |

## Initialization file

Clients that don't use `"positions": "lsp"` give diff-lsp its context (`Root:`, optional `Worktree:`, and the diff) in an initialization file. diff-lsp looks for one in this order:

1. A path on the command line: `diff-lsp --init <path>`, `--init=<path>`, or a bare `diff-lsp <path>` (`--init` wins if both are given)
2. The `DIFF_LSP_INIT_FILE` environment variable
3. The newest `diff_lsp_*` file in the system temp dir (`$TMPDIR`, as used by Emacs on macOS) or `/tmp`. It may be left over from another session, so it is skipped with `"positions": "lsp"`

If there is none, the root and the diff come from the client as described above, whatever `positions` is.

A root that is, or is under, a symlink (such as `/tmp` on macOS) is resolved before it's sent to the backends, which only recognise files by their real path. Results come back under the root you gave, so you stay in the path you opened; files outside the project keep the path the backend reports.

## Worktree Integration

`diff-lsp` supports an optional `Worktree:` parameter in its initialization tempfile. If provided, `diff-lsp` will attempt to start backend LSP clients in the specified subfolder. This is useful for monorepos or when working in a specific part of a large project. If the worktree subfolder does not exist, it falls back to the project root and shows a warning.

## When the checkout isn't the diff

Backends answer about the files on disk under the worktree (or root), so those need to be the version the diff shows. diff-lsp compares each diff line with the file before using it, ignoring differences in whitespace. Where the text differs, or the file or line doesn't exist, requests return nothing and diagnostics, symbols and diff locations are left out. The first such request shows a warning naming the file and the directory in use; it is shown once each time the diff buffer is opened or refreshed.

## Document Symbols (imenu / breadcrumb)

`textDocument/documentSymbol` on a diff buffer returns one top-level symbol (kind `File`) per file in the diff, spanning that file's lines in the buffer.  Underneath it are the symbols the backend LSP reports for the real source file, filtered to the ones that touch a visible (added or unmodified) hunk line and translated into diff-buffer positions.

- A symbol that starts or ends outside the hunk (e.g. a function whose signature isn't in the diff) is clamped to the visible lines; if its name isn't visible, its selection range points at the start of the visible part.
- Symbols with no visible lines are dropped; nesting (impl > fn, struct > field, ...) is preserved.
- Files without a running backend (or whose backend fails) still get their top-level entry, so imenu can jump between files.
- Both hierarchical (`DocumentSymbol[]`) and flat (`SymbolInformation[]`) backend responses are supported; flat responses are nested by range containment.

In Emacs this powers `imenu` and lsp-mode's headerline breadcrumb (`lsp-headerline-breadcrumb-mode`) in magit-status and code-review buffers.
