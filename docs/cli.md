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

| Situation                                                                    | Exit status                                                               |
| ---------------------------------------------------------------------------- | ------------------------------------------------------------------------- |
| Operation failed                                                             | non-zero                                                                  |
| `ji switch` could not change directory                                       | non-zero                                                                  |
| Post-operation error on the source or target (close/transfer/sync)           | non-zero, reported on stderr                                              |
| `--delete-files` failed to remove the directory                              | non-zero, after the `cd` rescue runs                                      |
| `ji new` failed and was unwound                                              | non-zero; the error names each unwind step and whatever it could not undo |
| Hook commands are unapproved, and no terminal to ask on                      | non-zero, before anything is touched                                      |
| Hook approval declined                                                       | non-zero, before anything is touched                                      |
| The approvals store cannot be trusted (malformed, or wrongly permissioned)   | non-zero, before anything is touched                                      |
| An approval could not be saved after being granted                           | **zero**, reported as a warning; the next run asks again                  |
| Third-party workspace could not be un-staled                                 | **zero**, reported as a warning                                           |
| `ji new` could not snapshot the entry or source workspace                    | **zero**, reported as a warning                                           |
| `ji new` could not repair the source workspace's staleness                   | **zero**, reported as a warning                                           |
| A `[post-start]` hook failed to start                                        | **zero**, reported as a warning                                           |
| Finder-metadata fidelity notes                                               | **zero**, reported as warnings                                            |
| `ji sync` found the workspaces already in sync                               | zero, prints `(ji)::sync already in sync`                                 |
| Finder metadata could not be handled on the source or target                 | non-zero, reported on stderr, including when already in sync              |
| `ji new` could not handle Finder metadata on its source or the new workspace | non-zero, after the `cd` directive is still written                       |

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
                  [--create-if-necessary]
```

Create a new workspace and switch to it.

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
| `--create-if-necessary`       | flag   | off     | If a workspace already matches `<BOOKMARK>`, switch to it instead of erroring                                                                   |

Two of those need care.

**`--path` is repository-root-relative**, matching the `workspace-path` template it overrides;
the TUI's Create dialog always uses the template. An absolute path is used as given.

**`--create-if-necessary` matching is not `ji switch` matching.** It takes the first workspace whose
name matches exactly, or that carries the named bookmark at or behind its head. It does not accept
change-ID prefixes and does not report ambiguity. When it does switch, `--revision`, `--path`, and
`--message` are silently ignored — the workspace already exists. No hook runs on that path, and so
no hook approval is needed.

### Which revision the new workspace starts on

`--revision` selects the **parent** of the new working-copy commit; `jj workspace add` always
creates a fresh child, so the revision you name is never reused as the working copy itself.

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

01. Hook approval — if the repository configures hooks that have not been approved, ask; a decline,
    or a non-interactive run with anything unapproved, stops here with the repository untouched
    ([configuration.md](configuration.md#hook-approvals))
02. Preflight — refuse a taken workspace name, an occupied destination, or a destination whose last
    component cannot serve as a workspace name (not valid UTF-8, or containing a control character),
    before anything is snapshotted
03. Snapshot the entry and source workspaces and capture their Finder metadata
04. Classify the revision, and step the source forward if needed
05. Create parent directories, then `jj workspace add`
06. Repair source staleness and restore Finder metadata
07. Attempt to create the bookmark, then export Git refs if the anchor workspace is colocated
08. Write `[templates]` files ([see configuration](configuration.md))
09. Run `[pre-start]` hooks sequentially, stopping at the first failure
10. Spawn `[post-start]` hooks in the background
11. Write a `cd` directive for the shell wrapper

On the CLI, a failure at any step from 3 through 9 unwinds what has been done — bookmark,
registration, destination directory, and the source workspace's revision — and exits non-zero. The
exceptions are the ones the unwind cannot reach and says so: a `[pre-start]` hook that changed the
destination before failing keeps it, hook side effects outside the destination stand, and the
snapshots in step 3 are ordinary repository operations that are never undone. Step 10 never unwinds
anything: a `[post-start]` hook that fails to *start* is reported and the exit status is unchanged,
and no exit code is collected from one that starts.

Step 6's staleness repair is reported rather than fatal — the workspace exists and is usable, and a
source left stale is fixed with `jj workspace update-stale`.

Step 7 exports before templates and hooks run, so hooks can read the bookmark with Git.
An export failure warns and creation continues.
Because ji can no longer prove that the operation head is the one it left,
a later failing hook keeps the workspace registration and directory instead of removing them.
On every exit, including after an unwind,
ji exports any further mutations it dispatched with `--ignore-working-copy`
when the anchor is colocated.
An export failure preserves the original creation error and adds context;
it never triggers an unwind.

The TUI diverges from step 7 onward: it keeps the workspace and reports each failure as a status
warning instead. Failing to build the hook variables skips steps 8-10 on both surfaces, since there
is nothing to expand them with.
[concepts.md](concepts.md#creating-a-workspace) has the per-surface table and the rules governing
what the unwind will and will not remove;
[troubleshooting.md](troubleshooting.md#a-ji-new-failed-part-way-through) has the recovery matrix
for what survives.

`ji-author`, if set, rewrites the author of the `(ji::step-forward)` revision from step 4 — not the
new workspace's own working-copy commit.

---

## `ji close`

```console
ji close [TARGET] [--source <SOURCE>] [--method <METHOD>] [--delete-files]
```

Integrate a workspace's work into a target, then forget the workspace. The two disposal methods do
not integrate: `abandon` discards the work, and `detach` keeps it while forgetting the workspace.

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
> via `--source default`, mirroring the TUI: closing it would remove the repository root.

### Methods

| Method         | Target required | Description                                                                                             |
| -------------- | --------------- | ------------------------------------------------------------------------------------------------------- |
| `adaptive`     | yes             | Picks `fast-forward` or `merge` from the sync state — see [operations.md](operations.md#close-adaptive) |
| `merge`        | yes             | Merge whose parents are the two workspaces' effective heads; the target's `@` **is** the merge          |
| `squash`       | yes             | Squashes the source's revisions into one, then merges                                                   |
| `fast-forward` | yes             | Moves the target's `@` onto the source's effective head with `jj edit`, creating nothing                |
| `detach`       | no              | Forgets the workspace and **keeps its revisions**, removing only unreferenced trivial heads             |
| `abandon`      | no              | Forgets the workspace and abandons its revisions, capped at 50                                          |

The CLI accepts any method in any sync state; only the TUI filters the list it offers. Every forced
combination runs except one: both squash methods need revisions to squash, so forcing them when the
source has none of its own (`InSync` or `TargetOnly`) fails while planning and mutates nothing.
Forcing `fast-forward` when the target has newer work moves the target backwards; the displaced
revisions survive as an anonymous branch. See
[what "Available in" means](operations.md#what-available-in-means).

For diagrams and the jj command sequences, see [operations.md](operations.md).

> **Close is not atomic.** The source workspace is forgotten *before* the merge, squash, or edit
> runs, so a later failure leaves it already gone. `--method abandon` is the exception to the
> exception: it checks its 50-revision cap before the forget, so an over-cap workspace is refused
> intact. See [failure boundaries](operations.md#failure-boundaries).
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

# Abandon a workspace and its revisions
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
| `squash`              | Squash the source's revisions into one, then merge with the target                                  |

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
   - With a positional `TARGET`: looked up by **exact** workspace name.
   - Without one: the `default` workspace, at the repository root. Errors if it cannot be found.
     **Exception:** for `close` this fallback applies only when `--source` is given; a bare
     non-disposal `ji close` (no target, no `--source`) errors and asks for a target.

Both lookups are exact-match, and a miss reports `workspace '<name>' not found`. The prefix and
bookmark matching described under [`ji switch`](#ji-switch) applies to that command only.

## Stale working copy detection

Before a mutating operation, ji checks whether the workspace's working copy is stale — jj's term for
a working copy that has not been updated to the current operation, most often because its own
working-copy commit was rewritten from another workspace. On a stale error ji prints:

```text
(ji)::stale working copy is stale — another tool modified the repo.
Fix with: jj workspace update-stale
```

and exits 1. See [troubleshooting.md](troubleshooting.md).
