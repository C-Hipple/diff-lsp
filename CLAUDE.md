# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Build & Test Commands

```bash
cargo build                  # Debug build
cargo build --release        # Release build
cargo test                   # Run all tests
cargo test test_name         # Run a specific test
cargo fmt                    # Format code
cargo fmt --check            # Check formatting
make check                   # Build + fmt check + clippy + test (CI equivalent)
```

## Architecture

diff-lsp is a **middleware LSP server** written in Rust. It sits between a text editor and backend language servers (rust-analyzer, gopls, pylsp, typescript-language-server), enabling LSP features (hover, goto-definition, find-references, goto-type-definition) inside diff buffers.

**Flow:** Editor → diff-lsp → parse diff → map line numbers → forward to backend LSP → return results

### Key Modules

- **`src/server.rs`** — Main LSP server (`DiffLsp` struct) implementing `tower_lsp::LanguageServer`. Handles LSP requests, maintains diff maps and backend connections, translates diff positions to source file positions.
- **`src/client.rs`** — `ClientForBackendServer` spawns and manages child LSP processes, communicating via JSON-RPC over stdin/stdout.
- **`src/parsers/`** — Diff format parsers behind the `Parsable` trait. Implementations: `MagitDiff` (magit-status buffers), `CodeReviewDiff` (code-review formats), both thin wrappers over the shared `hunk_walker::walk_hunks`. Produces `ParsedDiff` with line-number mappings.
- **`src/diagnostics.rs`** — Pure mapping of backend `publishDiagnostics` onto diff-buffer lines (`DiagnosticsStore`, `map_diagnostics_for_diff`, `DiagnosticsMode` from `initializationOptions.diagnostics`).
- **`src/line_index.rs`** — `LineIndex`: source line → diff-buffer line, shared by diagnostics, diff locations (`reverse_map.rs`) and document symbols (`symbols.rs`).
- **`src/parsers/`** — Diff format parsers behind the `Parsable` trait. Implementations: `MagitDiff` (magit-status buffers), `CodeReviewDiff` (code-review formats), both thin wrappers over the shared `hunk_walker::walk_hunks`, and `GitDiff` (plain `git diff`/`diff -u` output, used when the header block has no `Type:`). Produces `ParsedDiff` with line-number mappings.
- **`src/diagnostics.rs`** — Pure mapping of backend `publishDiagnostics` onto diff-buffer lines (`DiagnosticsStore`, `ReverseIndex`, `map_diagnostics_for_diff`, `DiagnosticsMode` from `initializationOptions.diagnostics`).
- **`src/project_root.rs`** — `ProjectRoot`: the root the editor gave and its symlink-free form. Backends only see the latter; their results are moved back under the former.
- **`src/backend_config.rs`** — Per-language backend command, args, options and settings from `initializationOptions.backends`; answers `workspace/configuration`.
- **`src/lifecycle.rs`** — Backend crash handling (`BackendExits`), stopping backends, and ending diff-lsp on `exit` / closed stdin (`StopSignal`).
- **`src/documents.rs`** — `OpenDocuments`, one per backend process: which source files are open there and their last-sent text. Works out the `didOpen`/`didChange`/`didSave`/`didClose` needed to match the open diff buffers.
- **`src/backend_events.rs`** — Relays backend `$/progress` and `window/showMessage` to the editor under fresh progress tokens; `EditorSupport` (hover format, progress) decides what is declared to backends.
- **`src/checkout.rs`** — Compares diff lines with the files on disk, so positions in a different checkout aren't looked up or mapped back.
- **`src/hover.rs`** — Maps a hover's `range` to the diff buffer.
- **`src/folding.rs`** / **`src/call_hierarchy.rs`** / **`src/workspace_symbols.rs`** — Folds by file and hunk; tagging call hierarchy items with their backend; merging `workspace/symbol` results.
- **`src/old_side/`** — Requests on removed lines (`initializationOptions.removedLines`): finds the diff's base commit (`git.rs`), runs a second backend per language with the old text open (`mod.rs`), and maps locations back (`mapping.rs`).
- **`src/lib.rs`** — `SupportedFileType` enum (Rust/Go/Python/TypeScript), file-type-to-LSP-command mapping.
- **`src/main.rs`** — Entry point. Reads init params from `/tmp/diff_lsp_*` tempfile, detects languages, starts the server; backend LSPs are spawned in `initialize`, once their configuration is known.

### Key Types

- `InputLineNumber(u32)` / `SourceLineNumber(u32)` — Newtype wrappers preventing confusion between diff-buffer line numbers and source-file line numbers.
- `ParsedDiff` — Contains `lines_map: HashMap<InputLineNumber, (String, DiffLine)>` mapping diff lines to source locations.
- `SourceMap` — Result of mapping a diff line to its source file, line number, and type.

### Initialization

The editor writes a tempfile at `/tmp/diff_lsp_*` containing `Root:`, optional `Worktree:`, and diff content. diff-lsp reads the most recent such file, detects file types from extensions in the diff, and spawns the appropriate backend LSP servers.

## Tests

Tests live in `tests/` with fixture data in `tests/data/`. Test files: `test_lib.rs` (parsing, line mapping), `test_server.rs` (init params, worktree), `test_code_review_server.rs` (code-review format), `test_raw_git_diff.rs` (git diff format), `test_diagnostics.rs` (diagnostics mapping), `test_client.rs` (backend response reading, diagnostics capture), `test_startup_fetch.rs` (`fetchOnStartup`, against a local origin), `test_line_index.rs` (reverse line index), `test_positions.rs` (column mapping), `test_robustness.rs` (large line numbers, malformed input, no-panic paths), `test_hunk_boundaries.rs` (renames, no-newline markers, where hunks end).
Tests live in `tests/` with fixture data in `tests/data/`. Test files: `test_lib.rs` (parsing, line mapping), `test_server.rs` (init params, worktree), `test_code_review_server.rs` (code-review format), `test_raw_git_diff.rs` (git diff format), `test_diagnostics.rs` (diagnostics mapping), `test_client.rs` (backend response reading, diagnostics capture), `test_positions.rs` (column mapping), `test_robustness.rs` (large line numbers, malformed input, no-panic paths), `test_hunk_boundaries.rs` (renames, no-newline markers, where hunks end), `test_paths.rs` (symlinked roots; spaces, quotes and non-ASCII in paths).
Tests live in `tests/` with fixture data in `tests/data/`. Test files: `test_lib.rs` (parsing, line mapping), `test_server.rs` (init params, worktree), `test_code_review_server.rs` (code-review format), `test_raw_git_diff.rs` (git diff format), `test_git_diff.rs` (plain git output, parser dispatch), `test_diagnostics.rs` (diagnostics mapping), `test_client.rs` (backend response reading, diagnostics capture), `test_positions.rs` (column mapping), `test_robustness.rs` (large line numbers, malformed input, no-panic paths), `test_hunk_boundaries.rs` (renames, no-newline markers, where hunks end).
Tests live in `tests/` with fixture data in `tests/data/`. Test files: `test_lib.rs` (parsing, line mapping), `test_server.rs` (init params, worktree), `test_code_review_server.rs` (code-review format), `test_raw_git_diff.rs` (git diff format), `test_diagnostics.rs` (diagnostics mapping), `test_client.rs` (backend response reading, diagnostics capture), `test_backend_config.rs` (backend configuration), `test_positions.rs` (column mapping), `test_robustness.rs` (large line numbers, malformed input, no-panic paths), `test_hunk_boundaries.rs` (renames, no-newline markers, where hunks end).
Tests live in `tests/` with fixture data in `tests/data/`. Test files: `test_lib.rs` (parsing, line mapping), `test_server.rs` (init params, worktree), `test_code_review_server.rs` (code-review format), `test_raw_git_diff.rs` (git diff format), `test_diagnostics.rs` (diagnostics mapping), `test_client.rs` (backend response reading, diagnostics capture), `test_lifecycle.rs` (backend crashes, retries, shutdown), `test_positions.rs` (column mapping), `test_robustness.rs` (large line numbers, malformed input, no-panic paths), `test_hunk_boundaries.rs` (renames, no-newline markers, where hunks end).
Tests live in `tests/` with fixture data in `tests/data/`. Test files: `test_lib.rs` (parsing, line mapping), `test_server.rs` (init params, worktree), `test_code_review_server.rs` (code-review format), `test_raw_git_diff.rs` (git diff format), `test_diagnostics.rs` (diagnostics mapping), `test_documents.rs` (source files opened/updated/closed in backends), `test_client.rs` (backend response reading, diagnostics capture), `test_positions.rs` (column mapping), `test_robustness.rs` (large line numbers, malformed input, no-panic paths), `test_hunk_boundaries.rs` (renames, no-newline markers, where hunks end).
Tests live in `tests/` with fixture data in `tests/data/`. Test files: `test_lib.rs` (parsing, line mapping), `test_server.rs` (init params, worktree), `test_code_review_server.rs` (code-review format), `test_raw_git_diff.rs` (git diff format), `test_diagnostics.rs` (diagnostics mapping), `test_client.rs` (backend response reading, diagnostics capture), `test_positions.rs` (column mapping), `test_robustness.rs` (large line numbers, malformed input, no-panic paths), `test_hunk_boundaries.rs` (renames, no-newline markers, where hunks end), `test_folding.rs` (folds by file and hunk), `test_more_requests.rs` (implementation, call hierarchy, workspace symbols).
Tests live in `tests/` with fixture data in `tests/data/`. Test files: `test_lib.rs` (parsing, line mapping), `test_server.rs` (init params, worktree), `test_code_review_server.rs` (code-review format), `test_raw_git_diff.rs` (git diff format), `test_diagnostics.rs` (diagnostics mapping), `test_client.rs` (backend response reading, diagnostics capture), `test_positions.rs` (column mapping), `test_robustness.rs` (large line numbers, malformed input, no-panic paths), `test_removed_lines.rs` (old side of the diff), `test_hunk_boundaries.rs` (renames, no-newline markers, where hunks end).

## Logging

Logs to `~/.diff-lsp.log` (info level, timestamped).
