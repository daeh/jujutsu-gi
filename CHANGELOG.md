# Changelog

## 0.3.0 - 2026-12-30

### Added

- `ji new --nested` creates a workspace inside the current one, under `.ji/workspaces/`,
  and prints its path instead of changing directory,
  for agents and scripts that can only write where they are.

### Changed

- `ji new` evaluates `--revision`, including the default `@`, in the workspace you run it from,
  not in `default`.
- You can run several `ji` commands at once.
  A repository lock serializes `new`, `sync`, `transfer`, `close`, and TUI changes other than Split.
- The TUI asks for confirmation before undoing or redoing an action
  that could also revert other changes, including saved file edits.
- `--method squash` combines only the workspace's own revisions.
  `--method abandon` preserves other workspaces' working-copy commits and their ancestors.
- `ji new` stops in a stale workspace and says how to update it.
- Building ji from source now requires Rust 1.101.
- ji now uses `shlex` to quote values in hook commands,
  so you may see different quoting in the logs.
  Leave placeholders such as `{{ workspace_path }}` unquoted.
  Inside double quotes, use the corresponding environment variable, as in `"$JI_WORKSPACE_PATH"`.

### Fixed

- Closing several workspaces into the same target concurrently no longer loses changes.
- `ji close --delete-files` refuses to delete a directory that contains another workspace,
  the repository, or the Git files jj needs.
- Cleanup after sync, transfer, and close keeps empty revisions that another workspace is on.
- `ji close` stops if the source gains work above its planned effective head.
  Except with `--method abandon`, it also preserves empty merges that jj would otherwise discard.
- When `ji new` fails, it preserves subsequent changes to the source workspace
  and leaves any bookmark that has moved in place.
- Undoing an action in the TUI no longer removes an edit saved just before it.
- Sync, transfer, and close no longer fail with "repo changed, please retry"
  when only `default` is colocated.
- ji reports the conflicting names and stops when two bookmarks such as `feat/x` and `feat-x`
  match the same workspace, or when a bookmark name looks like a full revision ID.
- ji no longer writes its state or log through a symlinked `.ji`.
- The close dialog keeps its options and keys visible on small terminals,
  and the deletion prompt shows which workspace it deletes.
- If a NUL byte prevents a hook from starting,
  ji now names the hook and the variable containing the byte,
  or says it found the byte in the command itself.

## 0.2.0 - 2026-12-04

### Added

- Hook approval: `[pre-start]` and `[post-start]` commands run only
  after you approve their exact text for the repository,
  so cloning a repository and running `ji new` no longer runs whatever its `.config/ji.toml` says.
  Editing a hook asks again.
  `ji config approvals` lists, adds, and removes approvals;
  see [docs/configuration.md](docs/configuration.md#hook-approvals).
- When `ji new` fails, it undoes what it can
  (the bookmark, the workspace, the directory it made) and reports anything it could not.
- Every hook variable is also exported as `JI_<NAME>` (`JI_WORKSPACE_PATH`, `JI_BOOKMARK`, …).
- The TUI marks broken workspaces with a blue `!`, and `x` offers to forget one.
- The TUI's Create dialog shows the path the `workspace-path` template produces.

### Changed

- The minimum supported jj is now 0.48.0 (Git 2.42 or later), and the minimum macOS is 15.
- ji's queries no longer read your user and system jj config,
  so your template and revset aliases cannot change their results.
  ji refuses to run while a repository- or workspace-level alias redefines a name its queries use,
  and names the alias to rename.
- Values substituted into hook commands are shell-quoted,
  so a bookmark or path can no longer inject commands.
- A relative `--path` resolves against the repository root rather than the current directory.
- `ji transfer` and `ji sync` exit non-zero when a step after the main operation fails,
  as `ji close` already did.
- Both squash methods are spelled `squash`; `merge-squash` and `squash-merge` are rejected.
- In a colocated repository, `ji new` creates a Git worktree per workspace, as jj does by default.
- In a colocated repository, ji exports its bookmark changes to Git at the end of each operation,
  because jj 0.48 does not export changes made with `--ignore-working-copy`.
- Updating a stale workspace in the TUI no longer saves `.ji/diffs` first; `Enter` and `a` still do.
- TUI operations run in the background; pressing Ctrl-C twice abandons one that hangs.
- Declining hook approval returns to the Create dialog with what you typed,
  and so does a refusal you can fix there, such as a taken workspace path or a revision jj rejects.
- Finder-metadata warnings about many files are grouped into one warning per workspace,
  and each warning gets its own line on the CLI and its own row in the TUI.

### Fixed

- Close, transfer, and sync refuse a stale source or target and say how to update it.
- A broken or unattached workspace, such as one left behind by renaming the repository directory,
  no longer makes every sync, close, and transfer fail; ji skips it and says so.
- An existing `[templates]` file is no longer overwritten,
  and a template can no longer write outside the workspace.
- Finder resource forks larger than 4 KiB are restored in full instead of truncated.
- `ui.color = "always"` or `ui.log-word-wrap` in your jj config no longer breaks ji's queries.
- A transfer under a revset alias that redefined `roots()`
  no longer reports success without rebasing.
- Workspace names containing spaces, and divergent operation heads, no longer break ji.
- The TUI operation log shows each operation's start time.
- The last-modified column no longer goes blank
  for a workspace whose working-copy change is divergent.
- Shell completion marks the current workspace even when its directory has moved since it was added.
- Long values in TUI text fields scroll to keep the cursor visible.
- In bash 3.2, Ctrl-C while `ji` runs stops the rest of the command line, as in bash 5, zsh,
  and fish.
- The shell wrapper removes its temporary file after Ctrl-C.
- Many robustness fixes: ji re-checks a workspace directory before acting on it,
  reads jj's output strictly, and escapes control characters in what it shows.

### Removed

- `ji hook`, an undocumented hidden subcommand.

## 0.1.6 - 2026-07-28

### Added

- macOS Finder-metadata fidelity: workspace operations (`new`, `close`, `transfer`, `sync`)
  now restore the Finder metadata (`com.apple.FinderInfo`, `com.apple.ResourceFork`)
  that jj strips whenever it materializes working-copy files,
  so Finder aliases survive workspace creation and merge-back.
  The restore writes can be disabled with the new `preserve-finder-xattrs` config key
  (default on); see [docs/xattrs.md](docs/xattrs.md).
- Fidelity warnings: ji reports hard links broken by materialization
  (jj cannot represent them; content is preserved, the shared inode is not)
  and aliases it cannot restore (no on-disk copy to take metadata from),
  on CLI stderr and in the TUI status line.

## 0.1.5

### Fixed

- **fish:** `ji switch`/`sync`/`transfer <TAB>` no longer fall back to file completion
  when a stale pre-0.1.4 static completion at `~/.config/fish/completions/ji.fish` shadowed
  Homebrew's dynamic vendor completion.
  `ji config shell install fish` now removes a redundant/stale user-dir completion
  when a vendor completion already provides one (and installs one only where nothing else does);
  `ji config shell status fish` reports the shadow.

## 0.1.4

### Added

- Dynamic, annotated shell tab-completion for workspace and bookmark arguments.
- `ji config shell install --all` installs integration for every shell that already has a config
  (zsh, bash, fish).
- `ji config shell status` now reports bypass aliases:
  a `ji` alias (or fish `function ji`) that shadows the wrapper,
  or a differently-named alias that runs the `ji` binary directly.
  `install` warns about any it finds.

### Changed

- Shell completions are now generated dynamically (clap_complete's dynamic engine)
  rather than statically; `ji config shell install` and the packaged Homebrew completions
  emit the same dynamic registration, so completion always reflects the installed binary.

## 0.1.3

### Added

- Reason-aware shell-integration notes:
  when `ji switch`/`new`/`close` can't change the shell's directory (the wrapper isn't active),
  `ji` prints why and how to enable auto-cd, replacing the raw `JI_DIRECTIVE_FILE not set` error.
  A `ji switch` that can't `cd` exits non-zero;
  `ji new` and a `close` that kept your directory exit zero.
  Closing the workspace you're standing in *and removing its files* prints a
  `current directory was removed — run: cd <root>` escape and exits non-zero.
- `ji config shell install` previews its edits and prompts `[y/N/?]` before writing;
  `--yes`/`-y` skips it (a non-interactive run auto-proceeds).
- `ji close` refuses to close the `default` workspace, matching the TUI.

### Changed

- Homebrew caveats and docs no longer use the "Homebrew won't edit your startup files" framing;
  the install one-liner now chains `ji config shell install`.

## 0.1.2

### Added

- Homebrew installation path.

## 0.1.1

### Changed

- `ji config shell` now detects the active shell from the parent process (via libproc),
  stopping at the nearest recognized shell ancestor, instead of the `$SHELL` login shell.
  It falls back to `$SHELL` only when no shell can be identified.
  `init`, `install`, and `uninstall` error clearly when the active shell is recognized
  but unsupported; `status` instead reports an unsupported active shell non-fatally
  (alongside `$SHELL`).
- Internal refactoring only, with no change to existing behavior:
  TUI key dispatch now delegates to each dialog's own `handle_key`,
  single-line text fields share a common `LineEditor`,
  and the jj-subprocess snapshot policy was consolidated and documented.

### Fixed

- Harden guards for handling of pending working-copy edits made between opening a dialog
  for a mutating operation (`sync`, `close`, and `transfer`) and executing the command.
  Previously, a workspace's uncommitted working copy changes could be stranded
  in a dangling head node.
  While this resulted in a vocal warning, the new guards should handle the edge cases more robustly.

## 0.1.0

Initial public release.
