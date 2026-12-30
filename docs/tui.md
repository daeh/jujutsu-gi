# TUI reference

Launch with `ji` (no subcommand) from any directory inside a
[jj](https://docs.jj-vcs.dev/latest/) repository.

The TUI is an interactive workspace browser: pick a workspace, inspect its revisions, and perform
workspace-level operations without dropping to the shell. Most of it is also available as
`ji <subcommand>` — see [cli.md](cli.md) — but not all: managing bookmarks (`b`), splitting a
revision (`v`), restoring an operation (`R`), undo/redo (`Z`/`Y`), resolving staleness (`u`), and
copying workspace fields (`c`) exist only here.

## Terms used on this page

- **Default workspace** — the workspace at the repository root, named `default`. ji treats it as the
  integration point and protects it from being closed or transferred from. (`default@` is a revset
  naming its working-copy commit — a revision, not the workspace.)
- **Stale workspace** — jj's term: a working copy that was not updated to the current operation.
  Usually its own working-copy commit was rewritten from another workspace; an interrupted update or
  a lost operation does it too.
- **Broken workspace** — a registered workspace that is unattached to this repository,
  or whose root cannot be resolved.
  An orphan with a missing directory is one cause; an unavailable root does not prove absence.
- **Singular bookmark** — the bookmark ji manages automatically for a workspace, identified by
  deriving a name from the `workspace-path` template and the workspace's actual name. `ji new`
  *attempts* to create the bookmark you asked for, and here a failure keeps the workspace and is
  reported as a status warning — so a workspace created in this dialog can end up without one, but
  never silently.

## Layout

Two panes, side by side:

- **Left pane** — the workspace list, with a sort indicator, an info panel, and the current
  workspace's path at the bottom. The info panel shows the selected workspace's description by
  default; press `i` to toggle to the changed-files view.
- **Right pane** — the commit graph (from `jj log`, with ji's default or a custom `log-template`).
  Press `?` or `/` to replace the graph with the help pane.

Focus is on either the workspace list or the graph pane. Press `Tab` to toggle; `Esc` returns focus
from the graph to the list.
The first click in an unfocused graph only focuses it.
With the graph focused, clicking a connector line selects the revision above it
when that revision appears in the workspace list.

## Workspace list columns

```text
@ default              abcd1234   main, (feature)   initial import
+ feature-login        efgh5678   login              wip: login UI
+ scratch              ijkl9012                      (no description)
```

- **Gutter** — `!` = broken workspace, `@` = current workspace, `+` = other.
  The broken marker takes precedence, including on the current workspace.
- **Name** — the jj workspace name
- **Change ID** — 8-character prefix of the workspace's working-copy commit change ID
- **Bookmarks** — those on the workspace's first listed revision, then in parentheses those *behind*
  it. "At the head" here means that first listed revision (falling back to the working-copy commit),
  not the [effective head](concepts.md#how-the-effective-head-is-computed)
- **Description** — first line of the working-copy commit description (or `(no description)`)

### Colors

| Color | Meaning                                                                |
| ----- | ---------------------------------------------------------------------- |
| Green | The current workspace                                                  |
| Red   | Stale — the working copy has not been updated to the current operation |
| Blue  | Broken — unattached to this repository, or its root is unavailable     |

Broken rows use a bold blue `!` and a blue name, taking precedence over stale red and current green.
Selecting one shows its diagnostic and cause-specific repair guidance in the status line.
The diagnostic includes the recorded path, even when the directory is missing.
An unavailable root means its resolution failed or jj supplied no recorded or renderable path;
it does not prove the directory is missing.

### Sort modes

Press `r` to cycle between:

1. **Log order** (default) — graph position
2. **Alphabetical** — by name
3. **Last modified** — by the committer timestamp of the workspace's most recent **non-empty**
   ancestor, newest first. Empty revisions, including ji's helper revisions, do not count as
   activity

The sort indicator in the left pane header shows the active mode.

## Global keybindings

These apply in the default view (not inside a dialog). The same list is available in the TUI by
pressing `?` or `/`.

### Navigation

| Key       | Action                                                              |
| --------- | ------------------------------------------------------------------- |
| `↑` / `k` | Move up (workspace list or graph, depending on focus)               |
| `↓` / `j` | Move down                                                           |
| `→`       | When on a workspace, step into its revision list                    |
| `←`       | Step back through the revision list; returns to workspace level     |
| `Enter`   | Switch to the selected workspace (writes `cd` to the shell wrapper) |
| `Tab`     | Toggle focus between workspace list and graph pane                  |
| `Esc`     | Return focus from graph to workspace list                           |

### Workspace operations (list focused)

| Key | Opens            | Description                                                        |
| --- | ---------------- | ------------------------------------------------------------------ |
| `n` | Create dialog    | Create a new workspace                                             |
| `x` | Close dialog     | Close the selected workspace                                       |
| `s` | Sync dialog      | Sync the selected workspace with another                           |
| `t` | Transfer dialog  | Transfer changes between workspaces without closing                |
| `v` | Revision picker  | Pick a revision to split (queues a split action)                   |
| `b` | Bookmarks dialog | Manage bookmarks on the selected workspace                         |
| `c` | Copy dialog      | Copy workspace metadata (path, name, change ID, etc.) to clipboard |
| `i` | (toggle)         | Toggle description vs. changed-files view in the info panel        |
| `r` | (toggle)         | Cycle sort mode                                                    |
| `u` | (action)         | Update a stale workspace (opens the update-stale dialog)           |
| `o` | Op log pane      | Swap the left pane for the jj operation log                        |

The `default` workspace cannot be closed (`x`) or transferred from (`t`).

For a broken workspace (including an orphan), `x` opens **Forget workspace?**
The prompt names the workspace, its path when available, and the cause.
Press `y` to run `jj workspace forget`, or `n` or `Esc` to cancel; other keys are ignored.
The directory is kept. If it still exists and holds a `.git` gitlink (a colocated workspace),
jj removes that file and runs `git worktree prune`.
ji refuses a gitlink it cannot prove belongs to this repository's worktrees.
ji re-checks the registration and broken state before forgetting it.
This repair action remains available even if an unrelated workspace's attachment is undetermined.

`Enter` can switch to a broken workspace with a usable root, with a warning and no command run
inside it. A missing root or one that cannot be resolved fails with "destination unavailable". See
[repair guidance](troubleshooting.md#was-skipped-by-this-operations-protection-snapshot).

### Attachment could not be determined

If an I/O error inside a resolvable root leaves its attachment to this repository undetermined,
the row is not marked broken.
The status line reports the affected workspace and error alongside:

> could not determine whether every workspace belongs to this repository

This blocks opening Sync (`s`), Transfer (`t`), and ordinary Close (`x`) dialogs,
and blocks confirmation in an already-open Sync, Close, or Transfer dialog.
An attempt reports the same message followed by "— retry".
It is separate from the [stale alert](#stale-alert);
the broken-workspace forget prompt remains reachable.

### Undo / redo

| Key | Action                                                                        |
| --- | ----------------------------------------------------------------------------- |
| `Z` | Undo the last ji action — `jj op restore` to the operation recorded before it |
| `Y` | Redo it — `jj op restore` to the operation recorded after it                  |

ji records the operation head before and after each undoable TUI action and keeps the pairs in
`.ji/action-history.json`, so `Z`/`Y` traverse only ji-initiated actions rather than every operation
in the repository.

Before undo or redo, ji snapshots pending file edits in every workspace it can,
skipping stale or missing workspaces.
`Z` and `Y` ask for confirmation if the restore might revert other changes,
including saved file edits.
Only jj's `export git refs` operations can intervene without a prompt.
A second `Z` also checks for work between the two recorded actions, even after a restart.

The prompt does not list the changes.
Press `Esc` to cancel, then `o` to inspect the [operation log](#operation-log-pane).
Press `Enter` at the prompt to restore the recorded state, including the files.

Three limits are worth knowing:

- **Only qualifying TUI actions are recorded.** CLI runs are not, and an action whose before and
  after operation heads are identical records nothing.
- **Persistence is best-effort.** If saving fails, ji warns on the status line.
  You can still undo in this session, but unsaved records are lost on exit.
- **`jj op restore` restores jj's state, not the world.** Deleted workspace directories, generated
  template files, restored xattrs, completed hook side effects, background processes, and a hook
  approval you granted — which lives in the global store, outside the repository — are all outside
  it. The delete-files step is not recorded at all, so `Z` cannot bring a directory back.
  A restore also reverts other operations within the restored span.

### Status line

While there is a status message, the help bar shows the keys that act on it as one block,
`STATUS:  p copy  P clear`, in the color of the most severe message.
Each warning from an operation starts its own row.
A warning listing more than four paths shows the first three and how many more there are,
and a row too wide for the terminal ends in `…`; `p` copies all of it.

| Key | Action                                           |
| --- | ------------------------------------------------ |
| `p` | Copy the current status message to the clipboard |
| `P` | Clear the status message                         |

### Graph pane (when focused)

| Key       | Action                  |
| --------- | ----------------------- |
| `k` / `↑` | Scroll up one line      |
| `j` / `↓` | Scroll down one line    |
| `u`       | Scroll up half a page   |
| `d`       | Scroll down half a page |

### General

| Key        | Action                                         |
| ---------- | ---------------------------------------------- |
| `?` or `/` | Toggle the help pane (replaces the graph pane) |
| `q`        | Quit                                           |

## Dialogs

Each dialog's footer lists its keys, main action first.
The main key is green, or red when the key is itself the destructive act:
removing a closed workspace's files, deleting bookmarks, or closing with the Abandon method.
A dim key is unavailable, and pressing it says why.

### Create

Opens on `n`. Four fields: the workspace path, the revision to start from, the bookmark name, and a
description.
The selected workspace is the source, captured when the dialog opens:
`n` refuses, with the reason on the status line, when no workspace is selected
or the selected one cannot be used as a workspace of this repository.

The revision field selects the parent by the [same three rules](concepts.md#creating-a-workspace) as
`ji new --revision`. A typed `@` means `default@` here. On the CLI it means the working-copy commit
of the workspace containing your current directory. The dialog steps the **selected** workspace
forward when needed. A relative path resolves against the repository root on both surfaces.

If another ji command holds the [repository lock](cli.md#taking-turns-in-one-repository), the TUI
waits behind the "Creating workspace" overlay.

The path field is read-only: it is the `workspace-path` template applied to the bookmark, and it
follows the bookmark as you type. It shows the end of a path wider than the field.
Focus it to scroll; `ji new --path` is the way to choose a different path.

| Key                 | Action                                                                                                        |
| ------------------- | ------------------------------------------------------------------------------------------------------------- |
| `Tab` / `↓`         | Next field                                                                                                    |
| `Shift+Tab` / `↑`   | Previous field                                                                                                |
| `→` / `←`           | In the revision field, cycle candidate revisions from the selected workspace's revision list                  |
| `←` / `→`           | In the path field, scroll one column                                                                          |
| `Ctrl+a` / `Ctrl+e` | In the path field, jump to the start or the end                                                               |
| `Enter`             | Confirm — asks for hook approval if needed, then creates the workspace, writes file templates, and runs hooks |
| `Esc`               | Cancel                                                                                                        |

Line-editing keys (inside any text field): `Ctrl+a` (start), `Ctrl+e` (end), `Ctrl+u` (delete to
start), `Ctrl+k` (delete to end), `Ctrl+w` (delete word backward), `Alt+b` / `Alt+f` (word
backward/forward), `Backspace` / `Ctrl+h` (delete character).
A value wider than its field scrolls to keep the cursor visible, and `…` marks a clipped side.
Printable keys, `y` included, always type into the field: only `Enter` confirms.

`Enter` is dim until there is a bookmark. Pressed on an incomplete form, it keeps the dialog, marks
the missing field, and says what is missing.

If you can fix the input, ji returns to the form with your entries intact and the reason on the
status line. Examples include a taken path, a
[shared bookmark name](troubleshooting.md#two-bookmarks-match-one-workspace), a bookmark containing
whitespace or control characters, or a revision that fails to resolve to one commit. Other refusals
return to the list.

### Close and Transfer

`x` opens Close and `t` opens Transfer.
Close forgets the source workspace.
Transfer keeps both workspaces open.
The dialog lists the operations available for the current sync state and previews each one.
On short screens it drops the diagram first, then the commands, to keep the controls visible.

- Select [abandon](operations.md#close-abandon) to see only the revisions it would abandon.
  Close offers it even if `default` contains all the source's work.
  In that case the list says `(no revisions to abandon)`.
- [Squash](operations.md#transfer-squash) appears only when the source has revisions of its own and
  no non-empty side branch leaves that set below its tip. If ji cannot check, the dialog reports the
  error.

#### Reading the preview

The preview is a **sketch, not a transcript**. It is genuinely useful for learning — it shows how
fast-forward, merge, rebase, and squash map onto `jj new`, `jj rebase`, `jj squash`, and friends,
and `c` copies it — but do not read it as the exact command list, and do not paste it.

What it leaves out: the pre-execution protection snapshots, the freshness checks, the
Finder-metadata capture and restore, and the post-operation `jj workspace update-stale` calls. It
also uses display notation that is not part of any command — `[workspace]` prefixes, `<merge>` for
the merge an operation is about to create, and `remove directory <path>` for a file deletion that ji
performs directly rather than by running `rm`.

**Bookmark destinations are not a sketch.** Every `jj bookmark set` line names the revision the
placement will actually use: the preview and the execution read one plan, built before the operation
runs. Destinations appear as the shortest prefix jj can prove unique, or in full — never as a
truncation that might match more than one revision. The merge case is the single exception, and it
is marked: `<merge>` is the revision the operation is about to create, so it has no id yet.

| Key           | Action                                                                                                                             |
| ------------- | ---------------------------------------------------------------------------------------------------------------------------------- |
| `↑` / `↓`     | Navigate the operation list                                                                                                        |
| `←` / `→`     | Cycle the target workspace                                                                                                         |
| `a`           | Jump to Adaptive                                                                                                                   |
| `1`–`4`       | Jump to a keyed operation                                                                                                          |
| `d`           | (Close only) Jump to Detach                                                                                                        |
| `b`           | (Close only, when the workspace has bookmarks other than its singular bookmark) Cycle bookmark action: NoAction → Advance → Delete |
| `k`           | (Close only) Toggle "delete files after close"                                                                                     |
| `c`           | Copy the planned jj command sequence to the clipboard                                                                              |
| `y` / `Enter` | Execute the highlighted operation                                                                                                  |
| `Esc`         | Cancel                                                                                                                             |

[Delete files](operations.md#delete-files-close-only) starts on.
Use `k` to turn it off before closing if you want to keep the directory.
With deletion on, ji checks the directory before closing and asks for confirmation afterward.
Check the workspace name and the end of the path in the prompt.
Press `y` to remove the files, or `n` or `Esc` to keep them.

### Sync

Opens on `s`. Shows the target selection and the derived operation.

| Key           | Action                       |
| ------------- | ---------------------------- |
| `←` / `k`     | Cycle to the previous target |
| `→` / `j`     | Cycle to the next target     |
| `Enter` / `y` | Execute the sync             |
| `Esc`         | Cancel                       |

If the two workspaces are already in sync, no operation is offered: the dialog displays `in sync`,
and the confirm key is dimmed and says so when pressed.

Both preview caveats that used to apply here are gone: a diverged sync now previews the merge from
the same effective heads execution merges, and both singular bookmark movements are shown in every
state where sync moves them. The [general caveats](#reading-the-preview) still apply.

### Bookmarks

Opens on `b`. Lists the bookmarks on the selected workspace with a per-bookmark action selector.

| Key                  | Action                                                                                                  |
| -------------------- | ------------------------------------------------------------------------------------------------------- |
| `n`                  | Open the new-bookmark popup                                                                             |
| `t` / `←`            | Set action: Tug — move the bookmark to the workspace's effective head, which is not necessarily its `@` |
| `x` / `→`            | Set action: Delete                                                                                      |
| `↑` / `k`, `↓` / `j` | Navigate bookmarks                                                                                      |
| `Space`              | Toggle selection for the current bookmark                                                               |
| `a`                  | Select all                                                                                              |
| `Enter` / `y`        | Apply the chosen actions to all selected bookmarks                                                      |
| `Esc`                | Cancel                                                                                                  |

The new-bookmark popup has two fields (name and change ID). `Tab` / `↑` / `↓` switch fields; `→` /
`←` cycle candidate change IDs; line-editing keys work as in the Create dialog; `Enter` confirms;
`Esc` cancels. ji refuses
[names that look like full revision IDs](troubleshooting.md#refusing-to-mutate-while-a-ref-is-named-like-a-revision-id).

### Copy

Opens on `c`. Lists workspace fields available for copying (name, path, change ID, short change ID,
etc.).
The change-ID row starts at the revision focused in the list and has its own cursor:
`←` / `→` move it through the workspace's revisions, and the graph highlights the one shown.

| Key       | Action                                                 |
| --------- | ------------------------------------------------------ |
| `↑` / `↓` | Navigate                                               |
| `←` / `→` | On the change-ID row, the next newer or older revision |
| `Enter`   | Copy the selected value and close the dialog           |
| `Esc`     | Cancel                                                 |

Every copy reports on the status line: what was copied, or why the clipboard refused it.
The same holds for status `p` and for `c` in Close and Transfer, which keeps its dialog open.

### Split (revision picker)

Opens on `v`. Lets you pick a revision from the selected workspace's revision list to split
interactively.

| Key                  | Action                                                                                                                                    |
| -------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| `↑` / `k`, `↓` / `j` | Navigate                                                                                                                                  |
| `Enter`              | Confirm — ji temporarily drops out of the alternate screen, runs `jj split` on the chosen revision interactively, then returns to the TUI |
| `Esc`                | Cancel without splitting                                                                                                                  |

Because `jj split` prompts you to choose hunks, ji hands the terminal back to jj for the duration of
the split. Your TUI state returns when the split finishes.

### Update stale

Triggered by `u` on a stale workspace. Lets you inspect the pending working-copy changes before
resolving the staleness with `jj workspace update-stale`.

jj snapshots the old working copy before updating: pending edits, and new files it would track.
New files excluded by ignore rules, `snapshot.auto-track`, or `snapshot.max-new-file-size`
are not in that snapshot.
After updating, ji reports the commit holding that snapshot and a `jj show` command to inspect it;
the commit can be abandoned once no longer needed.
If ji cannot identify it, a warning directs you to `jj op log`.
Diff files are saved only when you press `Enter` or `a`.
Until a diff is shown, the footer lists both dimmed, and pressing them says why.

The diff is loaded on a background thread on demand — press `d` to start it. The diff is not loaded
automatically because a stale workspace may have a large working copy, and ji does not want to block
the TUI. Diffs use the previewed commit even if the workspace has since moved to another commit.
Symbolic links and file type changes are listed as unsupported, without a content diff or save.
Saving rechecks each entry and skips it if its type, presence, or diff status changed since the
scan; edits that leave a regular file modified are saved using its current contents. A notice names
directories the scan could not read, so the list may be incomplete.

| Key                  | Action                                                                                            |
| -------------------- | ------------------------------------------------------------------------------------------------- |
| `d`                  | Start loading the diff (only if not already loaded or in progress)                                |
| `↑` / `k`, `↓` / `j` | Scroll the diff                                                                                   |
| `Enter`              | Save the currently selected diff under `.ji/diffs/`, keeping the file's path within the workspace |
| `a`                  | Save all diffs under `.ji/diffs/`, the same way                                                   |
| `y`                  | Resolve staleness (calls `jj workspace update-stale`)                                             |
| `Esc`                | Back to the list                                                                                  |

## Stale alert

A modal that blocks the TUI when the default workspace's working copy goes stale while the TUI is
running: another jj command rewrote that workspace's working-copy commit without updating its
files. The TUI checks whenever the repository's operation head moves,
and an operation refused because `default` is stale counts as the same observation.
The alert never replaces an open dialog, prompt or an operation's result:
it opens once the workspace list is showing and nothing is running.

| Key         | Action                                                              |
| ----------- | ------------------------------------------------------------------- |
| `r`         | Update the default workspace and report jj's preserved working copy |
| `q` / `Esc` | Quit the TUI                                                        |

Actions `n`, `s`, `t`, `x`, `v`, `b` open the stale alert instead of their normal dialog while
the repo is stale, subject to the attachment block above.
Confirming any repository or workspace change while the repo is stale opens the alert too.
The repairs, diff saves, finishing a close that already ran, Forget and Copy stay available.
For a broken non-default workspace, `x` opens the forget prompt even while the repo is stale.
If the default workspace is already stale when the TUI starts, the alert does not open by itself:
the TUI opens normally, and these actions open the alert until the workspace is updated with `u`.

## While an operation runs

Operations run in the background behind a working overlay that names them.
Keys, mouse input and pastes typed meanwhile are discarded, `q` included,
and so is anything typed while the result is being applied:
the next screen is drawn before ji reads input again.
Ctrl-C is the one exception, for an operation that does not finish (a hook waiting forever):
the first says "press Ctrl-C again to abandon …", and a second within 3 seconds restores the
terminal, reports what was abandoned, and interrupts ji's process group, the hook and any jj
command included, as Ctrl-C at an ordinary shell prompt would. Whatever the operation had done
by then stays done.
A confirmation's own checks (freshness, the source workspace, the approval store) run the same way,
so a refused confirmation comes back with its reason before any further key is read.

The update-stale diff is the exception: it loads while its dialog stays interactive.
Leaving the dialog while the diff still loads (`Esc`, or `y` to repair) cancels it,
and the next screen waits behind a "Finishing diff…" overlay until the diff has stopped;
a repair you chose then starts.

A confirmation that cannot proceed says why on the status line rather than doing nothing.
These keep their dialog: a Sync that is already in sync, a Close or Transfer with no operation
to offer, an empty bookmark name, a split with no revision selected, and, in the update-stale
dialog, saving before the diff has loaded or with nothing selected.
A refusal from a confirmation's background checks reopens Sync, Close and Transfer with the
reason in the dialog. [Create](#create) keeps the form for input errors.
Undo and redo say so when there is nothing to undo or redo.

## Operation log pane

Press `o` to swap the left pane for the jj operation log. The graph pane continues to show the repo
graph at the selected operation.

| Key                      | Action                                                               |
| ------------------------ | -------------------------------------------------------------------- |
| `↑` / `k`, `↓` / `j`     | Navigate operations                                                  |
| `s`                      | Toggle snapshot-op visibility                                        |
| `R`                      | Open the op-restore confirmation (restore to the selected operation) |
| `Z` / `Y`                | Undo / redo ji-initiated actions                                     |
| `Tab`                    | Toggle focus to the graph                                            |
| `o` / `Esc` (list focus) | Close the op log pane                                                |

## Config warning modal

If `.config/ji.toml` has template warnings (unknown variables, malformed delimiters), pressing `n`
(create) opens the `ConfigWarning` modal first. From the modal you can proceed to the Create dialog
with `Enter` or back out with `Esc`.
A workspace-path template missing `{{ bookmark }}` blocks proceeding.
See [configuration.md](configuration.md#template-validation).

## Hook approval modal

If the repository configures hooks that have not been approved, confirming the Create dialog opens
this modal before anything is created. It shows each unapproved command's exact text — control
characters escaped, since the text comes from a checked-in file ji did not write.
`Enter` or `y` approves the batch for this repository and proceeds.
`n` or `Esc` declines and returns to the Create dialog with everything you entered; nothing is
created, since ji has no mode that creates a workspace while skipping its hooks.
Other keys are ignored. Nothing has been touched either way: approval precedes every mutation.

Each confirmation of the Create dialog reads the store in the background,
behind the working overlay, and the modal decides against that read:
a hook approved earlier in the session is not asked about again,
and one whose approval was withdrawn is.
The store is written by the creation itself, also in the background,
and the plan is re-checked against a fresh read immediately before anything is created.
These checks are point-in-time, not atomic across the store and the repository.
See [configuration.md](configuration.md#hook-approvals).

## Summary of dialogs

| Dialog                   | Opened by                                                 | Confirm                 | Cancel                      |
| ------------------------ | --------------------------------------------------------- | ----------------------- | --------------------------- |
| Create                   | `n`                                                       | `Enter`                 | `Esc`                       |
| Hook approval            | confirming Create, hooks unapproved                       | `Enter` / `y`           | `n` / `Esc` back to Create  |
| Close                    | `x`                                                       | `y` / `Enter`           | `Esc`                       |
| Transfer                 | `t`                                                       | `y` / `Enter`           | `Esc`                       |
| Sync                     | `s`                                                       | `y` / `Enter`           | `Esc`                       |
| Bookmarks (tug/delete)   | `b`                                                       | `y` / `Enter`           | `Esc`                       |
| New bookmark             | `n` in Bookmarks                                          | `Enter`                 | `Esc` back to Bookmarks     |
| Copy                     | `c`                                                       | `Enter`                 | `Esc`                       |
| Split (revision picker)  | `v`                                                       | `Enter`                 | `Esc`                       |
| Update stale             | `u` on stale workspace                                    | `y`                     | `Esc`                       |
| Stale alert              | auto, on stale repo                                       | `r` to resolve          | `q` / `Esc` quits the TUI   |
| Config warning           | `n` when the config has warnings                          | `Enter` unless blocking | `Esc`                       |
| Op restore               | `R` in the op log pane                                    | `Enter`                 | `Esc`                       |
| Undo / redo confirmation | `Z` / `Y` if changes other than Git exports may intervene | `Enter`                 | `Esc`                       |
| Forget workspace         | `x` on broken non-default workspace                       | `y`                     | `n` / `Esc`                 |
| Confirm remove files     | after a close with delete-files                           | `y`                     | `n` / `Esc` keeps the files |
