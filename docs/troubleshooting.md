# Troubleshooting

## A workspace operation didn't change my directory

**Symptom:** `ji switch`/`new`/`close` did its work but the shell's `pwd` did not change; `ji`
printed a `(ji)::cd …` note.

[`ji new --nested`](cli.md#nested-workspaces) deliberately leaves the shell in place and prints the
path.

**Cause:** `ji` can only change the parent shell's directory when its wrapper is active. The note
says why it couldn't, and what to do:

- *enable auto-cd with: `ji config shell install`* — the wrapper isn't installed. On a terminal,
  `ji` offers to install it right there (`[y/N/?]`); declining is remembered per shell, and
  `ji config shell install` re-enables it.
- *installed but wasn't active for this command … — diagnose with: `ji config shell status`* — the
  session started before install, or you ran `command ji` / a full path, which bypasses the wrapper.
- *invoke `ji` as a bare command … — diagnose with: `ji config shell status`* — `ji` was run via a
  path or `command ji`, so the wrapper didn't intercept it. A `ji` **alias** pointing at the binary
  (e.g. `alias ji=/opt/homebrew/bin/ji`) causes this too; `ji config shell status` lists any such
  bypass alias or `function ji` shadowing the wrapper — remove it for auto-cd to work.
- *on-disk integration doesn't match ji — inspect with `ji config shell status`, then reinstall or
  remove the conflicting entry* — the on-disk wrapper drifted, or a conflicting integration was
  found.
- *auto-cd isn't supported for `<shell>`* — only zsh, bash, and fish are supported.

A `ji switch` that can't change directory exits non-zero (you stay in a valid directory). If
`ji close` removed the directory you were standing in and couldn't move you, it prints
`current directory was removed — run: cd <root>` — run that to escape the deleted directory.

See [shell-integration.md](shell-integration.md) for the mechanism and manual installation.

---

## fish tab-completion shows files instead of workspaces

**Symptom:** in fish, `ji switch`/`sync`/`transfer <TAB>` completes files and directories from the
current directory instead of the workspaces; `ji <TAB>` (subcommands) still works.

**Cause:** a stale or duplicate `~/.config/fish/completions/ji.fish` — typically written by an older
`ji config shell install` before completions became dynamic — shadows the correct completion. fish
autoloads the first `ji.fish` on `$fish_complete_path`, and the user directory comes first, so an
out-of-date file there wins over the dynamic one Homebrew ships in `…/vendor_completions.d/`.

**Fix:** `ji config shell install fish` — it removes the redundant/stale file when a vendor
completion provides completions (or refreshes it to the current dynamic form otherwise).
`ji config shell status fish` reports the shadow. You can also just delete
`~/.config/fish/completions/ji.fish` to fall through to the vendor completion.

---

## "working copy is stale — another tool modified the repo"

**Symptom:** CLI prints `(ji)::stale ...` and exits 1; the TUI shows a stale-alert modal.

**Cause:** Another process (you, another agent, another editor) changed the repository state since
the workspace's last snapshot.

**Fix:**

- **TUI:** press `u` on a stale workspace to open the update-stale dialog, inspect pending changes,
  and resolve. Or press `r` in the stale-alert modal to update the default workspace.
- **CLI:** `jj workspace update-stale`.

jj snapshots the old working copy before updating: pending edits, and new files it would track.
New files excluded by ignore rules, `snapshot.auto-track`, or `snapshot.max-new-file-size`
are not in that snapshot.
The TUI reports the preserved commit with a `jj show` command to inspect it;
you can abandon it once no longer needed.
If ji cannot identify the commit, it directs you to `jj op log`.
Only explicit `Enter` and `a` saves in the diff dialog write `.ji/diffs/`.

---

## `workspace <name> at <path> is stale`

**Symptom:** `ji new`, close, transfer, or sync reports the stale workspace and the repair command.

```text
workspace <name> at <path> is stale. Run `jj workspace update-stale` in <path> and then retry.
```

**Cause:** the workspace was already stale. During close, transfer, or sync, capturing pending edits
in an ancestor can also rebase the source and leave it stale. `ji new` stops before adding the
workspace. The TUI's Create dialog can report either `default` or the selected source.

**Fix:** run `jj workspace update-stale` in the named directory.
Updating clears this workspace's stale-state refusal.
Retry the operation; another workspace or a later check may still need attention.

---

## "jj could not render workspace <name>'s root"

**Symptom:** a workspace's diagnostic says jj could not render its root
and that `jj workspace root --name <name>` shows the root or its error.
After ji opens the repository, the workspace listing keeps these entries,
each with its own diagnostic.

**Cause:** jj failed to look up or render the recorded root, for example because
the workspace store is damaged.
If the default workspace's root cannot be resolved at startup, ji cannot open the repository.
An uninvolved workspace is skipped with an advisory during the protection snapshot;
an involved source or target, or the anchor workspace, is fatal.
ji also refuses to forget this workspace because it cannot verify ownership of its recorded root.

**Fix:** from a healthy workspace of the same repository,
run `jj workspace root --name <name>` with the reported name (quote names containing spaces).
Resolve the error it reports, then retry once jj can render the root.
This diagnostic does not establish that the workspace directory is missing or safe to delete.

---

## "was skipped by this operation's protection snapshot"

**Symptom:** sync, close, or transfer reports this advisory, shown wrapped, whether it succeeds or
fails (`<name>`, `<root>`, `<cause>`, and `<repair>` stand for the reported details; `at <root>` is
omitted when jj supplies no recorded or renderable path):

```text
workspace <name> at <root> was skipped by this operation's protection snapshot, because <cause>.
<repair> ji could NOT capture pending edits there: the files on disk are untouched,
but this operation may rewrite that workspace's revisions,
so reconciling it afterwards may need manual work.
```

**Cause:** the workspace is not attached to this repository, or its root cannot be resolved.
The common case is a repository directory that was renamed or moved.
In the default workspace, `.jj/repo` is the repository store;
in a linked workspace, it is a file containing a relative path from `.jj` to that store.
The linked workspace's pointer can still name the old location,
while jj's registry resolves the workspace root relative to the repository.
Thus `jj workspace list` can report the root even though `jj status` inside it fails with
`Error: Cannot access ...` and `No such file or directory (os error 2)`.

Only third-party workspaces can be skipped. For an involved workspace, such as a sync/transfer
source or target or a close source, ji fails with:

```text
workspace <name> is part of this operation, but <cause>. <repair>
ji cannot capture its pending edits, and will not operate on it in this state.
```

jj 0.48 reports recorded paths, so a deleted directory is reported as missing, with its path.
A root whose own resolution fails, for example through a symlink loop or a permissions problem,
is skipped when uninvolved, with an advisory naming the path and OS error.
This is not proof that the directory is missing or unattached.
If jj has no recorded path, ji says
"jj has no recorded root for this workspace (for example one whose removal was undone)".
An involved source or target, or the anchor workspace, is fatal in these states.
I/O errors inside a resolvable root (`.jj`, `.jj/repo`) still abort.
See [protection snapshot rules](operations.md#pre-execution-protection-snapshot).

**Fix:** follow the cause in the diagnostic.
Run `jj workspace forget <name>` from a healthy workspace of this repository
if you want to drop its registration, after checking which repository owns the directory.
It keeps the directory; if the directory still exists and holds a `.git` file,
jj removes that file and runs `git worktree prune`.
Otherwise:

- **Pointer names a missing path:** correct the relative path in the linked workspace's `.jj/repo`
  by hand, without a trailing newline, then run `jj workspace update-stale` in that workspace.
- **Missing `.jj/repo`:** recreate the pointer to this repository's store.
- **Missing `.jj` directory:** restore the workspace directory from a backup;
  repointing alone cannot restore its working-copy state.
- **Invalid `.jj/repo` entry or reference to a non-directory:** inspect before replacing it;
  something other than jj may be using that name.
- **Reference to another repository directory:** verify which repository owns it before changing
  anything. Do not simply repoint it; that could damage a legitimate workspace of another
  repository. Forget this repository's registration if it is the stale one.
- **Missing root:** restore the directory.
- **Root unavailable:** fix the reported path-resolution error;
  if jj has no recorded path, restore the registration or forget it.

jj 0.48 has no relink command.
`jj workspace` offers `add`, `forget`, `list`, `remove`, `rename`, `root`, and `update-stale`.
In the TUI, select the broken row for its diagnostic and repair guidance;
`x` opens the forget confirmation for a non-default workspace, and `y` confirms.

`ji switch` and the TUI's `Enter` can reach a broken destination with a usable root, with a warning
containing "Switching there anyway — nothing was run in it." A missing or unavailable root fails
with "destination unavailable".
`ji new` and the TUI's Create refuse to create from, or alongside, a broken workspace,
with a diagnostic.
If the workspace you run `ji` from is itself broken, the refusal comes earlier,
while ji locates the repository.

---

## "refused to forget"

**Cause:** before `ji close`, a `ji new` unwind, or the TUI's broken-row `x` forgets a workspace,
ji checks that its `.git` file belongs to this repository's Git worktrees.
It refuses a foreign, malformed, unreadable, or unresolvable gitlink.
It also refuses when the root jj would act on is the primary workspace,
the gitlink names the repository's own Git directory, or jj cannot render the recorded root.

If the error ends with "This repository is opened through this directory, so ji cannot close it",
keep that workspace. Forgetting a linked Git worktree can unlink the very `.git` file jj uses to
open the repository. Omitting `--delete-files` does not prevent that.

For other refusals, check which repository owns the directory before following the repair
instructions in the error.

---

## "The directories may have been moved"

`ji sync`, `ji transfer`, and `ji close` check each workspace they use before taking the entry
snapshots. If the directory registered for one workspace belongs to another, ji reports the path and
both names. This can happen when two workspace directories have traded places, even if you plan to
keep the files.

Use `jj workspace root --name <name>` to check each recorded path.
Put the directories back in their registered locations before retrying.

---

## "refusing to delete"

The [deletion check](cli.md#deleting-files) failed before close.
The workspace is still registered.

- If the message lists other workspaces, close or move those first. Check the paths even for
  workspaces missing from `jj workspace list`. A previous close may have left a directory containing
  `.jj`. [Repair](#was-skipped-by-this-operations-protection-snapshot) broken registrations before
  closing them.
- If the directory belongs to a different workspace, put the directories back.
  If ji cannot read part of the tree, fix that before retrying.
- To keep the files, omit `--delete-files` or switch deletion off with `k` in the TUI.
  A [refusal to forget](#refused-to-forget) still applies.

For `(ji)::removing refused`, the [close already ran](#workspace-directory-not-removed-after-close).

---

## ".ji is a symbolic link"

ji reports `.ji is a symbolic link; replace it with a directory`. Replace the link with a real
directory so ji can write its state. The TUI cannot start with a linked state directory. `JI_LOG=1`
warns and logs nothing if the current workspace's `.ji` is a link.

---

## "missing but already registered worktree"

**Cause:** forgetting a workspace whose directory is already gone
(including `x` on a missing row in the TUI) leaves Git's worktree registration.
`ji new` at that exact path then fails with Git's "missing but already registered worktree" error;
ji removes the empty directory it created for the attempt.

**Fix:** run `git worktree prune` from a healthy colocated workspace of this repository, then retry.
The next ordinary forget of a colocated workspace also runs the prune and clears the residue.

An unlink or prune failure can leave the same kind of residue even though jj's forget succeeds.
ji surfaces jj's warning lines prefixed `jj:` in close's warnings,
including when a later close step fails, in the creation unwind report, and in the TUI status line.
Resolve the warning's cause before retrying cleanup.

---

## `ji new` cannot establish the nearest workspace

**Cause:** from a subdirectory, ji checks afresh that the nearest ancestor holding a `.jj`
directory is the registered workspace it would use as the source.
A different, nearer `.jj` directory or an unreadable ancestor makes it refuse,
with the paths and affected registrations in the diagnostic.

**Fix:** inspect the named paths and resolve the nested workspace or access problem before retrying.
An unrelated root that cannot be resolved is skipped only after the nearest workspace is proved;
its advisory is reported once, whether creation succeeds or fails.

---

## "no workspace matching '<target>'"

**Symptom:** `ji switch <target>` errors.

**Cause:** The target matches no workspace name, change ID prefix, or bookmark (at-head or behind).
This fuzzy matching is specific to `ji switch`.

**Fix:** run `ji ls` to list workspaces and pick a valid name, change ID prefix, or bookmark.

---

## "workspace '<name>' not found"

**Symptom:** a `--source` or positional target argument to `close`, `transfer`, or `sync` errors.

**Cause:** those arguments are matched by **exact workspace name only**. Unlike `ji switch`, they
accept no change ID prefixes and no bookmark names.

**Fix:** `ji ls` for the exact names.

---

## "source and target are the same workspace"

`ji transfer` and close methods that use a target require two different workspaces.
Check `ji ls` and pass the intended target as a positional argument, even with `--source`.
If you give `--source` alone, the target defaults to `default`.

`ji sync` with the same workspace reports "already in sync".
`detach` and `abandon` ignore the target after looking up its name.

---

## "ambiguous target '<target>': matches ..."

**Symptom:** `ji switch` errors with a list of candidates.

**Cause:** The target argument is a prefix that matches multiple workspaces (e.g., a 1-char change
ID prefix that several workspaces share).

**Fix:** use a longer, unambiguous prefix, or the exact workspace name.

---

## Adaptive operation is unavailable

**Symptom:** `ji close <target> --method adaptive` or `ji transfer --method adaptive` fails, or the
adaptive entry is missing from the TUI dialog.

**Cause:** the sync state has no adaptive resolution:

- `InSync` — neither side has new work, so there is nothing to do
- `TargetOnly` (close only) — the source has no new work to move into the target

**Fix:** decide what you want the graph to look like, then choose accordingly:

| You want                                                  | Use                                                      |
| --------------------------------------------------------- | -------------------------------------------------------- |
| Nothing — the workspaces already agree                    | Nothing. `InSync` means the work is already there        |
| To bring the *target's* newer work into the source        | `ji transfer --method fast-forward-source`, or `ji sync` |
| To discard the source and keep its revisions in the graph | `ji close --method detach`                               |
| To discard the source and its own revisions               | `ji close --method abandon`                              |

**Do not simply "pick a specific method" to get past the error.** The CLI accepts explicit methods
in any sync state, subject to each method's checks. Forcing `close --method fast-forward` in
`TargetOnly` moves the target *backwards* onto the source's older revision, and the target's newer
work survives only as an anonymous branch. Parser acceptance is not a safety recommendation.

See [sync state detection](operations.md#sync-state-detection) and
[what "Available in" means](operations.md#what-available-in-means).

---

## A jj alias redefines a name ji relies on

**Symptom:** ji refuses with a message naming a jj config file, an alias, and the name it
redefines, for example
`…/jj/repos/<id>/config.toml: template-aliases.empty redefines `empty`, which ji relies on`.
An alias in the repository-level config, or in the `default` workspace's config, stops every ji
command that opens the repository.
An alias in another workspace's config stops every sync, close, and transfer in the repository,
including ones that do not involve that workspace.

**Cause:** your repository-level or workspace-level jj config defines a template or revset alias
with the same name as something ji's queries use.
ji reads the repository without your user config, but jj always loads these two layers, and an alias
there would change what ji reads.

**Fix:** rename the alias in the named file (`jj config edit --repo`, or `--workspace` in the
workspace it names).
Aliases ji does not use, such as the `trunk()` alias `jj git clone` writes, are fine.

---

## "refusing to mutate while a ref is named like a revision id"

jj resolves a tag or bookmark before a full change or commit ID with the same name. That could send
a command to the wrong revision. Creation, split, sync, transfer, close, and TUI bookmark actions
check for these names. Pending Git branches and tags count too, including remote branches jj could
turn into local bookmarks.

Follow the advice for each ref named in the error.
For a bookmark, use `jj bookmark rename <name> <new-name>`.
For a tag, check what it points to before considering deletion.
For a pending remote branch, the error gives a command to import it untracked.

`ji new` and the TUI's create-bookmark action also refuse a proposed bookmark name that looks like a
full revision ID. Choose a different name.

---

## Two bookmarks match one workspace

When ji turns a bookmark into a workspace name, it replaces `/` with `-`. For example, `feat/x` and
`feat-x` both give `feat-x`. `ji new` refuses to create such a pair, including when the other name
is a Git branch jj has yet to import.

If both bookmarks exist, ji reports `'feat-x' is ambiguous — these bookmarks all sanitize to it` and
lists the matches. Rename the **other** bookmark so the workspace keeps its own. For example, if you
created the workspace with `ji new feat/x`, use `jj bookmark rename feat-x other-feature` and retry.

---

## "repo changed externally, please retry" (or similar)

**Symptom:** an operation fails immediately after confirmation.

**Cause:** the operation log or the plan changed while ji was checking the repository.
See [operation-log validation](operations.md#operation-log-validation) for which changes matter.

**Fix:** retry so ji can plan from the current state. If the error says the workspace was forgotten,
[restore it first](#close-stopped-after-forgetting-the-workspace).

---

## Config warning modal appears on Create

**Symptom:** Pressing `n` in the TUI opens a `ConfigWarning` modal instead of the Create dialog.

**Cause:** `.config/ji.toml` has template warnings (unknown variables, malformed `{{...}}`
delimiters).

**Fix:** edit the config file to fix the flagged template strings. See
[configuration.md](configuration.md#template-validation) for the rules.

---

## Workspace directory not removed after close

The CLI keeps the directory unless you pass `--delete-files`.
The TUI keeps it if you switch deletion off or decline the confirmation.

If you see `(ji)::removing refused`, ji closed the workspace but the final check stopped deletion.
For example, another workspace may have appeared inside it, or someone may have restored the
registration. Read the reason before removing anything by hand. Check the directory's identity and
contents, including ignored files. Make sure it contains neither the repository nor any workspace
and save any files you need.

---

## Close stopped after forgetting the workspace

Check `jj op log` before retrying. Use the operation IDs from the failed close.

- **The next step was refused.** Run `jj op revert <operation>` with the ID of the
  `forget workspace` operation. This restores the registration and keeps intervening work.
  If ji described an empty merge before forgetting the workspace, that description stays.
- **The squash succeeded and the merge was refused.** Revert the two operations newest first.
  Run `jj op revert <operation>` with the squash operation's ID, then run it again with the
  `forget workspace` operation's ID. This keeps any edits saved between steps.
- **jj reported another error.** jj may have recorded the step before it failed.
  For example, a merge can succeed even if jj cannot write the files.
  Read jj's error and check which operations appear in the log before deciding what to revert.

Reverting an operation does not restore the Git worktree link.
If the workspace had a `.git` file, run `jj git colocation enable` inside it after restoring
its registration.

---

## Background hooks outlive a closed workspace

**Symptom:** After closing a workspace, a server started by a `[post-start]` hook keeps running.

**Cause:** `[post-start]` hooks are fire-and-forget by design — ji does not track them and cannot
stop them when the workspace is closed.

**Fix:** find the process and stop it by PID rather than by pattern — `pkill -f` with a loose
pattern will kill unrelated processes:

```console
pgrep -fl 'npm run dev'   # list matches with their command lines first
kill <pid>
```

If you need lifecycle-managed processes, run them under a supervisor such as `launchd`, `tmux`, or a
project runner instead of a `[post-start]` hook.

---

## Undo went too far

**Symptom:** Pressing `Z` in the TUI undid more than you intended.

**Fix:**

- Press `Y` to restore the recorded end of the action.
  That can be too early for [edits saved later](#undo-reverted-someone-elses-work-too).
- Press `o` to open the operation log and select the operation that includes the work you need.
  Press `R`, then confirm with `Enter`.
- From the shell, `jj op log` and `jj op restore <id>` expose the same history.

`Z` and `Y` follow the TUI actions in `.ji/action-history.json`.
CLI runs and actions that did not move the operation head are absent.
Before a restore, [ji checks for other work](tui.md#undo--redo), including pending file edits.
A second undo also checks the gap between recorded actions, even after a restart.
Only Git exports can intervene without a question.

**What undo cannot bring back.** `jj op restore` restores jj's state and nothing else. Deleted
workspace directories, generated template files, restored xattrs, completed hook side effects, and
background processes are all outside it — and `--delete-files` removals are not recorded in the
action history at all, so `Z` will never reach one.

After a close, `Z` restores the workspace registration and its recorded path,
but not its Git worktree.
If the workspace directory still exists, run `jj git colocation enable` inside it to recreate one
(jj 0.48.0, `cli/src/commands/git/colocation.rs:172-178`).

---

## Undo reverted someone else's work too

**Symptom:** pressing `Z` reverted another person's file edits or jj operations.

**Cause:** `Z` restores the whole repository to the operation recorded before the action.
Before undo or redo, ji snapshots pending edits in usable, non-stale workspaces.
The [confirmation](tui.md#undo--redo) covers snapshots and other operations except Git exports.
It does not list them. Work done during the action itself can fall inside the recorded span.

**Fix:** Press `Esc` to cancel, then `o` to inspect the operation log.
If you already confirmed, look for the last operation that still includes the missing work.
Press `s` in the log to show snapshots, which are hidden by default.
Select the operation you need, press `R`, and confirm with `Enter`.
`Y` restores the recorded end of the action, which can predate that work.

---

## Create errors with `bookmark '<name>' already exists`

`ji new` checks for a taken bookmark or a pending Git branch of the same name before the first
snapshot. Choose a different name, or use `ji new <bookmark> --create-if-necessary` to switch to a
matching workspace. The TUI can create the workspace without the taken bookmark and warns you.

A remote Git branch awaiting import also takes the name if it matches exactly.
With automatic tracking, jj can create a local bookmark when it imports the branch.
Run `jj git import` first, then check `jj bookmark list`.

"Tracked remote bookmarks exist for deleted bookmark" means the local bookmark was deleted but jj
still tracks a remote bookmark of that name. `ji new` stops before creation. Inspect
`jj bookmark list --tracked`. Use `jj bookmark set` to restore the local bookmark.
To stop tracking it, run the `jj bookmark untrack` command ji prints in the error.
The TUI treats this as a taken name.

When creating a workspace, ji refuses empty bookmark names and names containing whitespace or
control characters. ji quotes names that jj would otherwise interpret differently. If the bookmark
command itself fails after creation, [check the unwind report](#a-ji-new-failed-part-way-through).

---

## `ji close --method abandon` refuses: "safety cap"

**Symptom:** `ji close --method abandon` fails with
`refusing to abandon N revisions (safety cap is 50)`.

**Cause:** More than 50 revisions remain in `default@.."<source>"@`
after excluding revisions shared with another workspace.
ji checks the [cap](operations.md#close-abandon) before forgetting the source,
so the workspace stays registered and nothing is discarded.

**Fix:** select abandon in the [TUI close dialog](tui.md#close-and-transfer) to review the exact
set. The main revision list can include shared work. Transfer work you want to keep to another
workspace, then review the set again. Use `--method detach` if you only want to forget the
workspace.

---

## A `ji new` failed part-way through

**Symptom:** `ji new` errored. On the CLI it usually reports an unwind alongside the failure; in the
TUI the workspace exists and a warning explains what did not.

**Cause:** the CLI tries to undo the creation. Once `jj workspace add` succeeds, the TUI keeps the
workspace and reports errors. [concepts.md](concepts.md#creating-a-workspace) has the per-surface
table.

**Read the error first.** A CLI failure names each unwind step and its outcome — what was forgotten,
what was removed, and anything that could not be. That is the authoritative account of what is left.

**Then see what exists:**

```console
jj workspace list          # is the workspace registered?
ls <the path ji was using> # is the directory there?
jj bookmark list           # was the bookmark created?
```

**What can survive a CLI unwind, and why:**

| Residue                                                 | Why it remains                                                                                                                                         |
| ------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Anything a `[pre-start]` hook did outside the workspace | The unwind removes ji's directory, not a hook's effects elsewhere                                                                                      |
| The destination directory, with the hook's output       | ji detected changes in the directory after a `[pre-start]` hook failed                                                                                 |
| The destination directory, empty of hook output         | It was replaced, ji could not verify ownership, or the hook-output inventory was too large or unreadable                                               |
| The workspace registration *and* its directory          | ji could not retake the [repository lock](cli.md#taking-turns-in-one-repository), could not verify the registration, or could not forget the workspace |
| Empty parent directories on the path                    | A directory was replaced, could not be verified, or could not be removed; ji removes only unchanged, empty parents it created                          |
| The entry and source snapshots                          | Ordinary repository operations, never undone                                                                                                           |
| The created workspace's own commit                      | `jj workspace add --message` describes it, and a described commit is not discardable, so forgetting the workspace leaves it                            |
| The bookmark ji created                                 | It moved or ji could not confirm it still pointed to the workspace's original change                                                                   |
| A `(ji::step-forward)` revision                         | It changed, has descendants or references, is in use by a workspace, or could not be verified                                                          |
| The source workspace left in place                      | Its directory or commit changed, including a rebase or an edit saved on the step                                                                       |
| Running `[post-start]` processes                        | Detached and never reaped; a launch failure is reported, an exit code is not collected                                                                 |
| Whatever a failed unwind step names                     | Each step is best-effort and reports what it could not do                                                                                              |

A failed Git export during creation warns and continues.
If a later hook fails, ji cannot prove the operation head is the one it left,
so it deliberately refuses to forget the workspace and keeps its registration and directory.
This retention is a refusal to forget, not a failed forget command.
Read the report before deciding whether to forget and remove that workspace manually.

If ji cannot build the hook variables it **skips template writes and all hooks** — there is nothing
to expand them with. On the CLI that unwinds the creation; in the TUI a workspace with no generated
files that ran no hooks, plus a warning, is this case.

**Recovery.** Check the registration, [forget refusals](#refused-to-forget), and
[directory contents](#workspace-directory-not-removed-after-close) before cleaning up. Only forget a
workspace or delete a bookmark if you can verify it still belongs to the failed creation. Keep any
bookmark that moved. If the source is stale, run `jj workspace update-stale` there and check its
files.

A retained step can contain someone's work.
Use the revision ID from the report to inspect its description, diff, and descendants.

```console
jj show <step>
jj log --revision '<step>::'
```

Leave the step alone if it contains work, its description changed, or it has descendants. Check for
bookmarks, tags, and workspaces on it. Only use `jj abandon <step>` if it is still the original
empty `(ji::step-forward)` revision with one parent and nothing uses it.

If something appears at the destination after preflight, ji refuses to adopt it.
If the directory is replaced after ji creates it, the unwind retains it and its registration.
Read the report before removing anything.
`Z` restores jj state only; most of what a failed create leaves is filesystem state.

---

## `ji new` refuses to run a hook

**Symptom:** `ji new` fails with a message about hook commands that "have not been approved", and
nothing was created.

**Cause:** `.config/ji.toml` is checked into the repository and its hooks run arbitrary shell, so ji
asks before running one. This repository's hooks have not been approved, or one of them was edited
since it was — the approval is keyed to the exact text.

**Fix:** approve them, having read them:

```console
ji config approvals add --configured    # shows each command, then asks
ji config approvals list                # what is already approved, per repository
```

In a script or CI, use `--configured --yes`, which approves without prompting. In the TUI the same
gate appears as a modal when you confirm the Create dialog.

Declining cancels the command: ji has no mode that creates a workspace while skipping its hooks. If
you do not want a hook to run, remove it from `.config/ji.toml`.

---

## The approvals store cannot be trusted

**Symptom:** every `ji new` in a repository with hooks fails, naming
`~/.config/ji/approvals.toml` (or whatever `JI_APPROVALS_PATH` points at).

**Cause:** ji fails closed on a store it cannot vouch for — malformed TOML, unreadable, owned by
another user, not owner-only, or sitting in a directory that group or world can write. Anything else
would let another local process decide what runs on your machine.

**Fix:** the message names the remedy. Usually one of:

```console
chmod 600 ~/.config/ji/approvals.toml   # make it owner-only
chmod go-w ~/.config/ji                 # stop others replacing it
mv ~/.config/ji/approvals.toml{,.bak}   # start over; ji will re-ask
```

A merely *readable* directory (`0755`) is fine and is not what this refuses.

---

## Finder alias became a plain file

**Symptom:** a Finder alias in a workspace (or in the `default` workspace after a merge-back) opens
as a plain document instead of resolving; `ls -l@` shows no `com.apple.FinderInfo` attribute on it.
When the copy ji restored from had already lost its flag, a `finder alias:` warning says that copy
was already stripped.

**Cause:** jj stores only file content and mode. Whenever it writes a file into a working copy —
workspace add, a merge, update-stale — it writes a fresh one without xattrs, and the FinderInfo
xattr is what marks the file as an alias. ji restores the metadata around its own operations (see
[xattrs.md](xattrs.md)); files rewritten by plain jj commands, by an older ji, or with
`preserve-finder-xattrs = false` stay stripped.

**Fix:** the bookmark data survives, so re-add the xattr:

```console
xattr -wx com.apple.FinderInfo "616C69734D414353800000000000000000000000000000000000000000000000" <file>
```

Hard links are related but not repairable in place: jj writes each path as an independent file
(content preserved, shared inode lost) and ji warns (`hard link broken: …`). Re-link manually with
`ln -f <original> <copy>`, or use a symlink — the only link type jj represents faithfully.

---

## Build errors

**Symptom:** `task build` or `task release` fails.

**Fixes to try, in order:**

1. `task clean && task build` — clears caches and rebuilds from scratch
2. `rustup update stable` — refresh the Rust toolchain

If it still fails, open an issue with the full output of `task build:clean`.

`task update` also exists, but it is not a general build fix: it upgrades the toolchain *and*
rewrites dependency versions and the lockfile, so it changes what you are building. Use it when you
mean to update dependencies, not to get past a build error.
