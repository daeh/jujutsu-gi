# CLI reference

Every ji subcommand, its flags, its behavior, and how it fails.

> Most ji commands must be run from inside a [jj](https://docs.jj-vcs.dev/latest/) repository —
> they expect a `.jj/` directory somewhere in the ancestor path. The exceptions are
> `ji config shell init`, `install`, `uninstall`, and `status`, which manage your shell, and
> `ji config approvals list` / `remove`, which operate on the global approvals store; all of them
> work anywhere, with or without a usable `jj` binary. `ji config approvals add --configured` is
> not among them: it reads the repository's configuration, so it needs one.

## Terms used on this page

Brief versions. Full definitions are in [operations.md](operations.md#terminology); the model behind
them is in [concepts.md](concepts.md).

- **Default workspace** — the workspace at the repository root, named `default`. ji uses it as the
  fallback target for `transfer` and `sync`, and for `close` only when `--source` is given. A bare
  non-disposal `ji close` requires an explicit target. (`default@` is a revset naming that
  workspace's working-copy commit — a revision, not the workspace.)
- **Effective head** — the revision ji treats as a workspace's real tip, looking past the empty,
  trivially described revisions ji inserts. One definition; see
  [concepts.md](concepts.md#how-the-effective-head-is-computed). Bookmark destinations are decided
  from it before an operation runs and placed verbatim afterwards, rather than recomputed — see
  [the destination table](operations.md#singular-bookmark-automatic-behavior).
- **Adaptive** — a meta-method for close/transfer that inspects the sync state between source and
  target and picks a concrete method.
- **Disposal methods** — close methods that do not require a target: `detach` and `abandon`. Only
  `abandon` discards work; `detach` keeps the revisions and forgets just the workspace.

## Exit status

`ji` exits non-zero when the operation fails, and also when a **post-operation** step fails on a
workspace the operation directly mutated — a bookmark it could not place, a cleanup it could not
finish, a staleness it could not repair. Those steps run after the graph has already changed, so the
operation itself stands; the non-zero status is how a script learns the result is incomplete.

| Situation                                                                  | Exit status                                                               |
| -------------------------------------------------------------------------- | ------------------------------------------------------------------------- |
| Operation failed                                                           | non-zero                                                                  |
| `ji switch` could not change directory                                     | non-zero                                                                  |
| Post-operation error on the source or target (close/transfer/sync)         | non-zero, reported on stderr                                              |
| `--delete-files` refused before closing                                    | non-zero, workspace still registered                                      |
| `--delete-files` refused at deletion                                       | non-zero, workspace closed and files kept                                 |
| `--delete-files` failed to remove the directory                            | non-zero, after the `cd` rescue runs                                      |
| `ji new` failed and was unwound                                            | non-zero; the error names each unwind step and whatever it could not undo |
| Hook commands are unapproved, and no terminal to ask on                    | non-zero, before creation                                                 |
| Hook approval declined                                                     | non-zero, before creation                                                 |
| The approvals store cannot be trusted (malformed, or wrongly permissioned) | non-zero, before creation                                                 |
| An approval could not be saved after being granted                         | **zero**, reported as a warning; the next run asks again                  |
| Third-party workspace could not be un-staled                               | **zero**, reported as a warning                                           |
| The current workspace is stale at the start of `ji new`                    | non-zero, before adding the workspace                                     |
| Other initial snapshot failure during `ji new`                             | **zero** if creation succeeds, with a warning                             |
| `ji new` could not repair the source workspace's staleness                 | **zero**, reported as a warning                                           |
| A `[post-start]` hook failed to start                                      | **zero**, reported as a warning                                           |
| Finder-metadata fidelity notes                                             | **zero**, reported as warnings                                            |
| `ji sync` found the workspaces already in sync                             | zero, prints `(ji)::sync already in sync`                                 |
| Finder metadata could not be handled on the source or target               | non-zero, reported on stderr, including when already in sync              |
| `ji new` could not handle Finder metadata on its source or destination     | non-zero, after the `cd` directive or the `--nested` path                 |

The one deliberate exception is the third-party row. Those workspaces are incidental to the
operation — they became stale because a revision they descend from was rewritten — so ji repairs
them best-effort and reports what it could not do. The source and target are not incidental.

## Commands

- [`ji`](#ji) — launch the TUI
- [`ji switch`](#ji-switch) — switch to a workspace
- [`ji new`](#ji-new) — create a workspace
- [`ji close`](#ji-close) — close a workspace into a target
- [`ji transfer`](#ji-transfer) — transfer changes between workspaces
- [`ji sync`](#ji-sync) — sync two workspaces
- [`ji ls`](#ji-ls--ji-list) — list workspaces
- [`ji init`](#ji-init) — generate project config
- [`ji config`](#ji-config) — configuration subcommands

---

## `ji`

```console
ji
```

Launches the interactive TUI workspace switcher. See [tui.md](tui.md) for the full TUI reference.

Errors if the current directory is not inside a jj repository.

---

## `ji switch`

```console
ji switch <TARGET>
```

Switch to an existing workspace. For each workspace, ji checks whether `<TARGET>`:

- exactly matches the workspace name, or
- is a prefix of the workspace's change ID, or
- matches any bookmark on the workspace (at the head or behind it)

All workspaces that satisfy any of those conditions are collected.
If exactly one matches and its root is usable, ji switches to it.
If zero match, ji errors with `no workspace matching '<target>'`.
If more than one matches, ji errors with the ambiguous candidate list.

A broken destination with a usable root is allowed with a warning;
ji runs nothing inside it, so you can switch there to repair it.
A missing root or one jj cannot resolve fails with "destination unavailable".
The destination is re-checked before the directory change;
a replaced directory or changed registration is refused.
See [broken workspaces](troubleshooting.md#was-skipped-by-this-operations-protection-snapshot).

On success, ji writes a `cd <path>` directive for the [shell wrapper](shell-integration.md), which
moves the parent shell into the target workspace directory.

---

## `ji new`

```console
ji new <BOOKMARK> [--revision <REVISION>] [--path <PATH>] [--message <MESSAGE>]
                  [--nested] [--create-if-necessary]
```

Create a workspace and switch to it unless you pass `--nested`.

### Arguments

- **`<BOOKMARK>`** — required. The bookmark name for the new workspace. It drives:
  - the `{{ bookmark }}` variable in the `workspace-path` template
  - the bookmark ji attempts to create on the new workspace's `@`
  - forward slashes become hyphens when the name is used in a path

### Flags

| Flag                          | Type   | Default | Description                                                                                                                                     |
| ----------------------------- | ------ | ------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `-r`, `--revision <REVISION>` | revset | `@`     | A [jj revset](https://docs.jj-vcs.dev/latest/revsets/) resolving to exactly one revision; selects the **parent** of the new working-copy commit |
| `-p`, `--path <PATH>`         | string | —       | Override the `workspace-path` template. A relative path resolves against the **repository root**                                                |
| `-m`, `--message <MESSAGE>`   | string | —       | Description for the new workspace's working-copy commit                                                                                         |
| `--nested`                    | flag   | off     | Create inside the current workspace and print the path                                                                                          |
| `--create-if-necessary`       | flag   | off     | If a workspace already matches `<BOOKMARK>`, switch to it instead of erroring                                                                   |

**`--path` is repository-root-relative**, matching the `workspace-path` template it overrides;
the TUI's Create dialog always uses the template. An absolute path is used as given.

**`--create-if-necessary` matching is not `ji switch` matching.** It takes the first workspace whose
name matches exactly, or that carries the named bookmark at or behind its head. It does not accept
change-ID prefixes and does not report ambiguity. When it does switch, `--revision`, `--path`, and
`--message` are silently ignored — the workspace already exists. An immediate match skips hook
approval. If another process creates the workspace during approval or while ji waits, ji checks
again and switches to it. Neither switch runs hooks.

### Nested workspaces

`ji new <BOOKMARK> --nested` creates a workspace under `.ji/workspaces/` at the root of the
workspace containing your working directory. The
[path template](configuration.md#workspace-path--string) supplies the directory name. You cannot
combine `--nested` with `--path` or `--create-if-necessary`.

On success, stdout contains only the absolute path followed by a newline. ji leaves your shell in
place, even with shell integration. On creation failure stdout is empty. A post-creation error can
still give you a path and a non-zero exit status. Check stderr for diagnostics and
[what remains](troubleshooting.md#a-ji-new-failed-part-way-through). See
[Nested workspaces](concepts.md#nested-workspaces) for an example.

### Which revision the new workspace starts on

ji evaluates `--revision` in the workspace containing your working directory, with or without
`--nested`. The default `@` means that workspace's working-copy commit. The revision selects the
**parent** of the working-copy commit that `jj workspace add` creates.

| Revision you asked for                  | Parent used   | Source workspace                                           |
| --------------------------------------- | ------------- | ---------------------------------------------------------- |
| An interior revision (not a graph head) | that revision | untouched                                                  |
| A trivial graph head                    | its parent    | untouched                                                  |
| A non-trivial graph head                | that revision | stepped forward with a `(ji::step-forward)` revision first |

The stepped workspace is the one containing your current directory — **not** whichever workspace
owns the revision you named. Point `--revision` at another workspace's head and ji will build on it
without stepping its owner. See [concepts.md](concepts.md#creating-a-workspace).

### Phases, and what a failure leaves behind

Creation is **not transactional**, but a failure is unwound as far as it can be. In order:

01. Ask for [hook approval](configuration.md#hook-approvals) if needed. Declining or running without
    a terminal and with unapproved hooks stops creation before the first snapshot. With `JI_LOG=1`,
    ji has already opened `.ji/subprocess.log` in the current workspace.
02. Check the workspace name, destination, and bookmark. ji refuses a taken workspace name, an
    occupied destination, or a final path component that is invalid UTF-8 or contains a control
    character. It also refuses an empty bookmark name, whitespace or control characters in it, a
    [taken name](troubleshooting.md#create-errors-with-bookmark-name-already-exists), a
    [shared name](troubleshooting.md#two-bookmarks-match-one-workspace), or a
    [ref named like a revision ID](troubleshooting.md#refusing-to-mutate-while-a-ref-is-named-like-a-revision-id).
    For `--nested`, ji then prepares `.ji/.gitignore` and `.ji/workspaces/.gitignore` in the current
    workspace.
03. Snapshot the current workspace and capture its Finder metadata.
    A [stale working copy](troubleshooting.md#workspace-name-at-path-is-stale) stops creation.
04. Create any missing parent directories and the destination directory
05. Resolve and classify the revision, step the source forward if needed, and run `jj workspace add`
06. Repair source staleness and restore Finder metadata
07. Attempt to create the bookmark, then export Git refs if the anchor workspace is colocated
08. Write `[templates]` files ([see configuration](configuration.md))
09. Run `[pre-start]` hooks sequentially, stopping at the first failure
10. Spawn `[post-start]` hooks in the background
11. Write a `cd` directive for the shell wrapper or print the path for `--nested`

Wait for `ji new` to return before writing in the destination.
A failure during steps 4–9 can cause ji to remove the directory as it undoes the creation.
The snapshots and any hook effects outside the destination stand.
Read stderr to see what remains.
If a `[post-start]` hook fails to start, ji warns without changing the exit status.
It does not collect exit codes from background hooks.

Step 6's staleness repair is reported rather than fatal — the workspace exists and is usable, and a
source left stale is fixed with `jj workspace update-stale`.

Step 7 exports before templates and hooks run, so hooks can read the bookmark with Git. An export
failure warns and creation continues. If ji cannot verify the operation head after an export
failure, a later hook failure leaves the workspace registered and its directory in place. On every
exit, including after an unwind, ji exports any further mutations it dispatched with
`--ignore-working-copy` when the anchor is colocated. An export failure preserves the original
creation error and adds context; it never triggers an unwind.

The TUI allows a taken bookmark name in step 2.
From step 7 on, it keeps the workspace and reports failures as status warnings.
If ji cannot build the hook variables, it skips steps 8–10 on both surfaces.
[concepts.md](concepts.md#creating-a-workspace) has the per-surface table and the rules governing
what the unwind will and will not remove;
[troubleshooting.md](troubleshooting.md#a-ji-new-failed-part-way-through) has the recovery matrix
for what survives.

If set, `ji-author` rewrites only the author of the `(ji::step-forward)` revision from step 5.

### Taking turns in one repository

Several agents can request new workspaces or close into the same target concurrently.
A repository lock serializes `ji new`, `ji sync`, `ji transfer`, and `ji close`.
The TUI uses the same lock for changes except Split, which can leave an editor open.
The CLI holds the lock through file deletion.
The TUI releases it while asking about deletion and takes it again to check and remove the files.

The lock is advisory and uses the repository directory itself.
On volumes without support for this lock, ji proceeds without it.
After a second of waiting, the CLI prints a notice on stderr.
Before creating, ji checks hook approval again.

ji releases the lock before `[pre-start]`, so hooks can overlap.
If a hook fails, the CLI takes the lock again to unwind.
If it cannot, it keeps the workspace and reports what remains on stderr.

Plain `jj` commands and file edits do not wait for ji.
When another writer interferes, ji makes up to five attempts at jj commands it can safely repeat.
If contention persists, the command can fail with jj's own error.

---

## `ji close`

```console
ji close [TARGET] [--source <SOURCE>] [--method <METHOD>] [--delete-files]
```

Forget the source workspace, then integrate its work into the target.
The disposal methods skip integration.
`detach` keeps the work and `abandon` discards only revisions no other workspace uses.

### Arguments and flags

| Argument / Flag     | Required                                                   | Default                                         | Description                                       |
| ------------------- | ---------------------------------------------------------- | ----------------------------------------------- | ------------------------------------------------- |
| `[TARGET]`          | yes, for non-disposal methods (unless `--source` is given) | the `default` workspace, only with `--source`   | Target workspace name (positional)                |
| `--source <SOURCE>` | no                                                         | the workspace containing your current directory | Workspace to close                                |
| `--method <METHOD>` | no                                                         | `adaptive`                                      | Close method (see table below)                    |
| `--delete-files`    | no                                                         | off                                             | Remove the source workspace directory after close |

The disposal methods do not require a target. If you pass one anyway it is still resolved — an
unknown name errors — but nothing uses it.

> **The `default` workspace can't be closed.** `ji close` refuses it, whether as the cwd source or
> via `--source default`. ji also [refuses to forget](troubleshooting.md#refused-to-forget) a
> workspace whose linked Git worktree jj uses to open the repository, even if you keep its files.

### Deleting files

With `--delete-files`, ji checks the source before closing and again before deletion. It refuses if
the recorded path is a symlink, the directory belongs to a different workspace, or it contains this
repository or the Git entry jj uses to open it. Another workspace inside also blocks deletion, even
if moved, broken, or unregistered. The two searches cover the entire directory and can take several
seconds on a large tree.

A [refusal before close](troubleshooting.md#refusing-to-delete) leaves the workspace open. A
[refusal at deletion](troubleshooting.md#workspace-directory-not-removed-after-close) keeps the
files and reports the reason. Both [exit non-zero](#exit-status).

### Methods

| Method         | Target required | Description                                                                                                   |
| -------------- | --------------- | ------------------------------------------------------------------------------------------------------------- |
| `adaptive`     | yes             | Picks `fast-forward` or `merge` from the sync state — see [operations.md](operations.md#close-adaptive)       |
| `merge`        | yes             | Merge whose parents are the two workspaces' effective heads; the target's `@` **is** the merge                |
| `squash`       | yes             | Squashes the source's own revisions into one, then merges                                                     |
| `fast-forward` | yes             | Moves the target's `@` onto the source's effective head with `jj edit`, creating nothing                      |
| `detach`       | no              | Keeps the work and [cleans up trivial heads](operations.md#close-detach)                                      |
| `abandon`      | no              | [Abandons up to 50 revisions](operations.md#close-abandon), preserving revisions shared with other workspaces |

The CLI accepts explicit methods in any sync state. Both close and transfer
[refuse a squash](operations.md#transfer-squash) if the source has no revisions of its own. Forcing
`fast-forward` when the target has newer work moves the target backwards; the displaced revisions
survive as an anonymous branch. See
[what "Available in" means](operations.md#what-available-in-means).

For diagrams and the jj command sequences, see [operations.md](operations.md).

> **Close is not atomic.** ji forgets the source workspace before merging, squashing, or editing.
> If the source changes, ji can stop
> [before or after `jj workspace forget`](operations.md#close-methods).
> See [failure boundaries](operations.md#failure-boundaries).
>
> **Bookmark handling.** The CLI issues no advance or delete command for bookmarks other than the
> singular one, which is still managed automatically. That describes ji's commands, not the outcome
> — jj moves a bookmark itself when the revision it points at is rewritten. For deliberate
> placement, use the TUI close dialog's bookmark-action toggle (`b`), or run `jj bookmark set` /
> `jj bookmark delete` after `ji close` returns. See
> [operations.md](operations.md#bookmark-actions-on-close).

### Example

```console
# Close the current workspace into the default workspace with adaptive merge
ji close default

# Squash a specific workspace into another, deleting its files
ji close main --source feature-login --method squash --delete-files

# Abandon a workspace and its own revisions
ji close --method abandon
```

---

## `ji transfer`

```console
ji transfer [TARGET] [--source <SOURCE>] [--method <METHOD>]
```

Move work between two workspaces. Both remain open afterward — that is the difference from
`ji close`.

### Arguments and flags

| Argument / Flag     | Required | Default                                         | Description                       |
| ------------------- | -------- | ----------------------------------------------- | --------------------------------- |
| `[TARGET]`          | no       | the `default` workspace                         | Target workspace name             |
| `--source <SOURCE>` | no       | the workspace containing your current directory | Source workspace                  |
| `--method <METHOD>` | no       | `adaptive`                                      | Transfer method (see table below) |

### Methods

| Method                | Description                                                                                         |
| --------------------- | --------------------------------------------------------------------------------------------------- |
| `adaptive`            | Picks `fast-forward-target`, `fast-forward-source`, or `merge` from the sync state                  |
| `merge`               | Merge with both effective heads as parents; both workspaces step forward onto their own child of it |
| `fast-forward-target` | Move the target onto a new `(ji::fast-forward)` child of the source's effective head                |
| `fast-forward-source` | The mirror image                                                                                    |
| `rebase`              | Replay the source's revisions onto the target's effective head, preserving their shape              |
| `squash`              | Squash the source's own revisions into one, then merge with the target                              |

`rebase` is linear only if the source's own revisions are; `--source roots(...)` carries descendants
and preserves their topology.

Full diagrams and jj command sequences: [operations.md](operations.md).

---

## `ji sync`

```console
ji sync [TARGET] [--source <SOURCE>]
```

Converge two workspaces. If one side is behind the other, ji fast-forwards it. If both have new
work, ji creates a merge with both effective heads as parents — and then puts
**each workspace on its own step-forward child of that merge**, so neither ends up sitting on it or
on the other's `@`.

Unlike `ji close` and `ji transfer`, `ji sync` takes no `--method` flag: the strategy follows from
the sync state.

If the two workspaces are already in sync, ji prints `(ji)::sync already in sync` and exits 0.
The protection phase and the Finder-metadata restore still run,
so a failure on the source or target is reported and exits non-zero.
Post-operation bookmark and cleanup failures on either workspace are reported and exit non-zero; see
[exit status](#exit-status).

Defaults: `TARGET` is the `default` workspace; `--source` is the workspace containing your current
directory.

---

## `ji ls` / `ji list`

```console
ji ls
```

Prints one line per workspace:

```text
@ default              abcd1234   main, (feature)   (no description)
+ feature-login        efgh5678   login              wip: login UI
```

Columns:

- **Gutter** — `@` = current workspace, `+` = other
- **Name** — workspace name
- **Change ID** — 8-character prefix of the working-copy commit's change ID
- **Bookmarks** — those on the workspace's first listed revision, then in parentheses those behind
  it. "At the head" here means that first listed revision (falling back to the working-copy commit),
  not the [effective head](concepts.md#how-the-effective-head-is-computed)
- **Description** — first line of the working-copy commit's description, truncated to 60 chars

---

## `ji init`

```console
ji init
```

Generates `.config/ji.toml` in the repo root from the annotated template. Errors if the file already
exists.

See [configuration.md](configuration.md) for the full field reference.

---

## `ji config`

```console
ji config init                       # same as ji init
ji config shell init [SHELL]         # print shell integration to stdout
ji config shell install [SHELL]      # install shell integration
ji config shell uninstall [SHELL]    # remove shell integration
ji config shell status [SHELL]       # report integration state
ji config approvals list             # list approved hook commands, per repository
ji config approvals add --configured # approve this repository's configured hooks
ji config approvals remove <ID>      # withdraw a repository's approvals
```

`[SHELL]` is one of `zsh`, `bash`, `fish`; it defaults to the active shell — the one that invoked
`ji`, found by walking the process tree — falling back to `$SHELL` when no shell can be identified.

### `ji config init`

Alias for `ji init`.

### `ji config approvals`

Manages the hook-approval store — which repositories may run which hook commands. The mechanism,
the store's location and its failure semantics are in
[configuration.md](configuration.md#hook-approvals); this is the command surface.

| Subcommand                 | Scope           | Behavior                                                                                                        |
| -------------------------- | --------------- | --------------------------------------------------------------------------------------------------------------- |
| `list`                     | global store    | Prints each repository identity and its approved commands, with control characters escaped. Needs no repository |
| `add --configured [--yes]` | this repository | Re-reads the configured hooks, shows the unapproved ones, and stores them. `--yes` skips the prompt             |
| `remove <IDENTITY>`        | global store    | Drops that repository's approvals. Needs no repository                                                          |

`--configured` is required: there is no free-form template argument, because hook templates are
multiline and shell-sensitive and one retyped at a shell prompt is not the one that would run. A
repository identity is its canonical path, exactly as `list` prints it.

Without `--yes` and without a terminal, `add` exits non-zero rather than approving anything.

### `ji config shell init [SHELL]`

Prints the shell wrapper function to stdout.

### `ji config shell install [SHELL]`

Installs the shell wrapper. Idempotent. On a terminal it previews the changes and prompts `[y/N/?]`
before writing (`?` re-shows the diff); a non-interactive run (piped/CI) writes directly. With no
`[SHELL]` it targets the active shell; `--all` instead installs for
**every shell with an existing config** (skipping shells with none, reported per shell). Flags:
`--all`, `--dry-run` (print the diff without writing), `--force` (install even if integration is
detected elsewhere, or overwrite non-ji-managed files), `--yes`/`-y` (skip the prompt). `--all` and
an explicit `[SHELL]` are mutually exclusive. For fish, when a dynamic completion is already
provided on `$fish_complete_path` (e.g. Homebrew's `vendor_completions.d/ji.fish`), install relies
on it and removes a redundant/stale user-directory copy instead of writing one that would shadow it.
See [shell-integration.md](shell-integration.md) for target locations and manual install.

When `ji switch`/`new`/`close` can't change the directory because the wrapper isn't installed, on a
terminal it offers to install integration right there (`[y/N/?]`); declining is remembered per
shell.

### `ji config shell uninstall [SHELL]`

Removes the wrapper files and rc stanza that `install` added. Flags: `--dry-run`, `--force` (also
remove non-ji-managed files).

### `ji config shell status [SHELL]`

Reports install state, drift, any cross-file integration hits, and any bypass aliases — a `ji` alias
(or fish `function ji`) that shadows the wrapper, or a differently-named alias that runs the `ji`
binary directly. For fish it also reports whether the user completion is shadowing (or being
shadowed by) another `ji.fish` on `$fish_complete_path`, and how to resolve it.

---

## Source and target resolution

`close`, `transfer`, and `sync` share the same source/target resolution rules:

1. **Source**
   - With `--source <SOURCE>`: looked up by **exact** workspace name.
   - Without `--source`: the workspace containing your current directory — ji resolves the workspace
     root, so a subdirectory works. Errors if you are not inside a workspace.
2. **Target**
   - `TARGET` is positional even with `--source`. ji looks it up by **exact** workspace name.
   - Without one: the `default` workspace, at the repository root. Errors if it cannot be found.
     **Exception:** for `close` this fallback applies only when `--source` is given; a bare
     non-disposal `ji close` (no target, no `--source`) errors and asks for a target.

Both lookups are exact-match, and a miss reports `workspace '<name>' not found`. The prefix and
bookmark matching described under [`ji switch`](#ji-switch) applies to that command only.

`transfer` and close methods that use a target
[require distinct workspaces](troubleshooting.md#source-and-target-are-the-same-workspace).
Syncing a workspace with itself reports that it is already in sync.
If the [directories have traded places](troubleshooting.md#the-directories-may-have-been-moved),
ji refuses to use them.

## Stale working copy detection

Before a mutating operation, ji checks whether the workspace's working copy is stale — jj's term for
a working copy that has not been updated to the current operation, most often because its own
working-copy commit was rewritten from another workspace. If an entry snapshot fails because the
workspace is stale, ji
[names the workspace and its path](troubleshooting.md#workspace-name-at-path-is-stale). For other
stale errors you may see the following message.

```text
(ji)::stale working copy is stale — another tool modified the repo.
Fix with: jj workspace update-stale
```

ji exits 1. See [troubleshooting.md](troubleshooting.md).
