.. title:: Configuration

Initialization
--------------

A standard LSP client that sets ``"positions": "lsp"`` in its ``initializationOptions`` needs no initialization file: see `Standard LSP clients`_.

Other clients initialize ``diff-lsp`` from an initialization file that contains the context for the current diff session. It looks for one in this order:

1. An explicit path passed on the command line: ``diff-lsp --init <path>``, ``--init=<path>``, or a bare positional ``diff-lsp <path>``. ``--init`` wins if both are given.
2. The ``DIFF_LSP_INIT_FILE`` environment variable.
3. The most recent file matching ``diff_lsp_*`` in the system temp directory (``$TMPDIR`` if set, which Emacs uses on macOS) or in ``/tmp``. If both have one, the newest wins. It may be left over from another session, so it is skipped with ``"positions": "lsp"``.

An explicit path is the most reliable option when several editors or sessions run at the same time.

Backend LSPs
------------

``diff-lsp`` starts a backend LSP for each language found in the initialization file. A language that first shows up in a later diff gets its backend started on demand when that buffer is opened.

If a backend binary is missing or fails to initialize, ``diff-lsp`` keeps running without it and sends a ``window/showMessage`` warning such as ``pylsp not found; Python features disabled``. That backend isn't retried for the rest of the session.

A running backend that crashes is restarted the next time it's needed, with a warning, and disabled after 3 restarts.

Tempfile Format
~~~~~~~~~~~~~~~

The initialization tempfile supports the following fields:

* ``Root: <path>``: (Required) The absolute path to the project root.
* ``Worktree: <subfolder>``: (Optional) A subfolder within the root to use as the working directory for backend LSP clients.
* ``modified <file>``, ``new file <file>``, ``deleted <file>``: Used to detect which languages should be activated based on file extensions.
* ``diff --git ...``: Standard git diff headers are also parsed to detect active languages.

A root that is, or is under, a symlink (such as ``/tmp`` on macOS) is resolved before it's sent to the backends, which only recognise files by their real path. Results come back under the root you gave, so you stay in the path you opened; files outside the project keep the path the backend reports.

Initialization Options
----------------------

``diff-lsp`` reads the following keys from the LSP ``initializationOptions`` sent by your editor:

* ``diagnostics``: which diff lines receive backend diagnostics.

  * ``"added"`` (default): only added (``+``) lines, i.e. new problems introduced by the change.
  * ``"visible"``: added and unmodified context lines.
  * ``"off"``: never publish diagnostics to diff buffers.

.. code-block:: json

   {"diagnostics": "visible"}

* ``positions``: how lines are counted in requests and results.

  * ``"legacy"`` (default): 1-based lines of the initialization file, headers included.
  * ``"lsp"``: 0-based lines of the document text the client sent, as the LSP spec says.

* ``diffType``: ``"code-review"``, ``"my-code-review"`` or ``"magit-status"``; how to read text that has no ``Type:`` header.
* ``fetchOnStartup``: whether to run ``git fetch origin`` in the background at startup.
  ``true`` (default) or ``false``. The ``refresh`` and ``fetch`` commands always fetch.
* ``removedLines``: what to return for hover, definition, type definition and references on removed lines.

  * ``off`` (default): nothing.
  * ``base``: look them up in the files as of the commit the diff was made against. This starts a second backend process per language, on the first such request. See the README for how the commit is found.
* ``backends``: configures the backend LSP of each language. The keys are ``rust``, ``go``, ``python``, ``typescript``, ``javascript``, ``c``, ``cpp``, ``java``, ``ruby`` and ``haskell``. Unset options keep their defaults.

  * ``command``: the program to run, a name on ``PATH`` or an absolute path.
  * ``args``: an array of arguments, replacing the default ones.
  * ``initializationOptions``: sent to the backend as is when it starts.
  * ``settings``: the backend's settings as a nested object, including the server's own section name.
  * ``enabled``: ``false`` never starts a backend for the language.

.. code-block:: json

   {
     "backends": {
       "python": {"command": "pyright-langserver", "args": ["--stdio"]},
       "go": {"settings": {"gopls": {"staticcheck": true}}},
       "ruby": {"enabled": false}
     }
   }

Standard LSP clients
--------------------

With ``"positions": "lsp"``, everything comes from the client:

* The project root is ``rootUri``, else the first workspace folder, else ``rootPath``. To use a worktree, make it the root. An initialization file named explicitly overrides this.
* The diff is the text of ``textDocument/didOpen``, kept up to date by full-text ``didChange``. The document doesn't have to be a file.
* The type of diff is the text's ``Type:`` header, else the document's ``languageId`` if it is one of the ``diffType`` values, else the ``diffType`` option.
* Backends are started on demand for the languages in the diff.

The same happens, but with 1-based lines, for a client that doesn't set ``positions`` when there is no initialization file.

Worktree Integration
--------------------

Worktree integration allows ``diff-lsp`` to start backend LSP clients (like ``rust-analyzer`` or ``gopls``) in a specific subfolder of your project instead of the root.

How it works
~~~~~~~~~~~~

1. When ``diff-lsp`` reads the initialization tempfile, it looks for the ``Worktree:`` field.
2. If ``Worktree: <subfolder>`` is present, ``diff-lsp`` joins this subfolder with the ``Root`` path.
3. If the resulting path exists, ``diff-lsp`` uses this path as the current working directory when spawning backend LSP clients.
4. If the worktree subfolder does not exist, ``diff-lsp`` falls back to using the ``Root`` path and shows a warning.

This is particularly useful for monorepos or projects where the LSP should be scoped to a specific part of the codebase.

Diff Locations
--------------

For references, goto-definition, goto-type-definition and goto-implementation, backend LSPs return locations in real
source files. When such a location falls on a source line that is visible in the diff buffer (an
added or unmodified line of a hunk for that file), ``diff-lsp`` additionally returns the matching
location inside the diff buffer, so navigation during a code review can stay in the review.

The diff location uses the diff buffer's URI, the diff buffer line, and the character shifted past
the diff line's marker: the same marker width used when mapping requests to the backend (1 column
for ``+``/``-``/space; 2 columns for code-review-server buffers, which render
``"+ "``/``"- "``/``"  "``).

Configure it via ``initializationOptions``:

.. code-block:: json

   { "diffLocations": "both" }

* ``both`` (default): diff locations first, followed by all source locations, deduplicated.
  A single (scalar) definition becomes a list ``[diff location, source location]``.
* ``prefer``: source locations that are visible in the diff are replaced by their diff location;
  all other locations are returned as-is.
* ``off``: backend results are returned unchanged.

``LocationLink`` results map ``targetUri``, ``targetSelectionRange`` and ``targetRange`` (if the
end of the target range is not visible in the diff it collapses to the selection start).
Locations outside the project ``Root`` are never mapped, and removed lines
only for requests made on a removed line with ``"removedLines": "base"``.

Emacs (lsp-mode) example:

.. code-block:: elisp

   (lsp-register-client
    (make-lsp-client
     ;; ...
     :initialization-options '(:diffLocations "prefer")))
