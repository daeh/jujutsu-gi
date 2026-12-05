# Concepts

How ji models a repository, in jj's own vocabulary.

This page assumes you use jj. It does not teach jj — for that, read the
[official documentation](https://docs.jj-vcs.dev/latest/). What it does explain is the handful of
ji-specific ideas you need in order to predict what a ji operation will do to your commit graph
before you run it: effective heads, sync states, the empty revisions ji inserts, and the bookmark it
manages for you.

[operations.md](operations.md#terminology) is the reference definition list. This page is the
explanation.

## Workspaces, working copies, and `@`

A jj **workspace** is a working copy plus its associated repository. One repository can back many
workspaces, which is what makes ji useful: several working copies of the same repository, each on
its own line of work, sharing one operation log and one set of commits. Git calls this a worktree.

Each workspace has an associated **working-copy commit**, addressed by the revset `<name>@` — so
`default@` is the working-copy commit of the workspace named `default`, and `@` is the working-copy
commit of whichever workspace you are standing in. Those associations are not necessarily
one-to-one: jj's view maps workspace names to commits many-to-one, so more than one workspace name
can resolve to the same revision.

Two naming conventions follow from that, and this documentation holds to both:

- **The `default` workspace** is the workspace at the repository root, the one jj creates with the
  repository. ji treats it as the integration point — the default target for `transfer` and `sync`,
  and for `close` when `--source` is given — and refuses to close it.
- **`default@` is a revision**, not a workspace. Where you see it in these pages, a revision is
  meant.

jj 0.48 reports workspace roots as recorded paths.
ji recognizes the current workspace by directory identity,
including when a parent directory was renamed or replaced by a symlink after registration.
This governs the `@` markers in `ji ls` and the TUI,
the source of `close`, `transfer`, and `sync` without `--source`,
and the follow-up `cd` after closing the current workspace.

## Heads, triviality, and effective heads

Three different things get called a "head" around ji. They are not variants of one idea.

A **graph head** is jj's: a revision with no descendants. A **working-copy commit** is `<name>@`.
And an **effective head** is ji's own notion — the revision ji treats as the real tip of a
workspace's work, looking past the empty revisions ji itself inserts.

### Trivial revisions

ji calls a revision **trivial** when it is empty (no file changes), has a single parent, and carries
a trivial description. A description counts as trivial when it is:

- empty;
- free of whitespace — any single unbroken token, punctuation included;
- a single line beginning `(ji::`; or
- exactly what jj's configured `templates.new_description` would produce.

The second rule is broader than it looks. A revision you described `wip` or `fix` is trivial by this
test, and ji will step past it — or clean it up — as if you had left it undescribed. Give a revision
you want kept a description with a space in it.

### How the effective head is computed

One rule, used everywhere: sync states, fork points, merge parents, the inputs to rebase and squash,
and the TUI's bookmark tug.

Bookmark placement uses it too, but at one remove worth knowing about: an operation decides each
bookmark's destination from this value *before* it runs, then places on that decision verbatim
rather than recomputing the walk afterwards. The two agree except where the operation itself changes
what the walk would find — see
[the destination table](operations.md#singular-bookmark-automatic-behavior).

It first asks whether `@` is a graph head. If it is not, `@` is the answer — even when `@` is empty
and trivially described. Only when `@` is a *trivial graph head* does ji walk backwards, starting
from `@-`.

The walk stops at the first revision that has content, at a merge, at the root, or after ten steps —
and at that limit the deepest revision examined becomes the answer even if it is still trivial.
"Content" means a non-empty file change **or** a non-trivial description, so an empty revision with
a real description stops the walk.

Two things use something else:

- **The disposal set for `close --method abandon`** — see [revision sets](#three-revision-sets).
- **The bookmark columns in `ji ls` and the TUI** — a bookmark is shown as being "at the head" when
  it sits on the first revision of the workspace's displayed list, falling back to the working-copy
  commit.

## Comparing two workspaces

`ji sync`, `ji transfer`, and `ji close` all begin by working out how two workspaces relate.

### The selected fork point

ji evaluates `latest(fork_point(src_eff | tgt_eff))` over the two effective heads.
`fork_point()` can return several incomparable common ancestors; `latest()` then picks one of them
by committer timestamp. So this is a *chosen* common ancestor — the **selected fork point** — and
not "the" last common ancestor in any graph-theoretic sense. The diagrams in
[operations.md](operations.md) label it `lca`.

### The four sync states

The state is two booleans: whether each effective head is at the selected fork point.

| Sync state   | Source at fork point | Target at fork point | Meaning                   |
| ------------ | -------------------- | -------------------- | ------------------------- |
| `InSync`     | yes                  | yes                  | Neither side has new work |
| `SourceOnly` | no                   | yes                  | Only the source has moved |
| `TargetOnly` | yes                  | no                   | Only the target has moved |
| `Diverged`   | no                   | no                   | Both have moved           |

`Diverged` is ji's term for this relationship between two workspaces. It has nothing to do with jj's
*divergent change*, which is one change ID with more than one visible commit.

The `adaptive` method reads the sync state and dispatches to a concrete method; see
[adaptive resolution](operations.md#adaptive-resolution).

### Three revision sets

ji works with three different sets of revisions, and keeps them apart deliberately. None of them
means "the revisions this workspace owns" — two non-default ranges can overlap once one workspace
takes in the other's work, and `::default@` includes ancestors that originated elsewhere.

| Set                                                      | Revset              | Produced for                                                                                                                            |
| -------------------------------------------------------- | ------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| A non-default workspace's default-relative revision list | `default@.."<ws>"@` | the TUI revision list and `→`/`←`; `close --method abandon`; and `ji ls`, which computes it to classify bookmarks without displaying it |
| The ancestry shown for the `default` workspace           | `::default@`        | the same surfaces, for `default` only                                                                                                   |
| Source-side input to rebase and squash                   | `lca..src_eff`      | `transfer --method rebase`, and the squash step of `squash` / `squash`                                                                  |

Read `x..y` as jj defines it — `::y ~ ::x`, the ancestors of `y` that are not ancestors of `x`. It
is a set, not a path, and none of these is necessarily linear. In particular `lca..src_eff` is not
"everything after the fork point": when the fork points are incomparable it can contain another
common ancestor that does not descend from the selected one.

One consequence worth knowing before you run `transfer --method rebase`:
`jj rebase --source roots(...)` moves those roots **and all their descendants**, which can reach
revisions outside the nominal range — including one serving as another workspace's working-copy
commit.

## Creating a workspace

`ji new` picks the **parent** for the new workspace's working-copy commit. It never reuses an
existing revision as the working copy itself: `jj workspace add` always creates a fresh child.

In a colocated repository, jj 0.48 gives each new workspace its own Git worktree:
a `.git` file (gitlink) at the workspace root and a `.jj/.gitignore` file.
Git's HEAD is detached at the working-copy commit's parent,
or unborn when that parent is the root commit.
`ji new` follows jj's default; set jj's `git.colocate = false` to opt out.
See [export to Git](operations.md#export-to-git)
for when ji exports its own mutations and reports warnings.

| Revision you asked for                  | Parent ji uses                                             |
| --------------------------------------- | ---------------------------------------------------------- |
| An interior revision (not a graph head) | that revision                                              |
| A trivial graph head                    | its parent, making the two working-copy commits siblings   |
| A non-trivial graph head                | that revision, after stepping the source workspace forward |

Which workspace gets stepped depends on the surface, and **neither surface works it out from the
revision you named**: the CLI steps the workspace containing your current directory, while the TUI
Create dialog steps the workspace selected in the list. Point either at another workspace's head and
ji will build on that commit without stepping its owner.

Why step at all? At the jj level, a workspace goes stale when its own working-copy commit is
rewritten from elsewhere — one of several causes, alongside an interrupted update and a lost
operation. Stepping the source in the third case leaves the two new working-copy commits as siblings
rather than parent and child. Treat that as a reading of the graph rather than a guarantee: the
exception above shows it is not one.

**Creation unwinds what it can, and is still not transactional.** Phases run in order:
hook approval, preflight, entry and source snapshots, revision classification, optional source step,
path preparation, `jj workspace add`, staleness repair and metadata restore, bookmark, Git export,
template files, `[pre-start]`, `[post-start]`.
When a phase fails, ji attempts a best-effort **unwind** of what it has already done,
in reverse order: delete the bookmark it created,
forget the workspace registration without snapshotting it,
remove the destination directory if ji created it,
and put the source workspace back on the revision it was on,
abandoning the `(ji::step-forward)` revision if that revision is still exactly the one ji made.
In a colocated anchor, ji exports after the bookmark and before hooks,
and again after unwind mutations.
An export failure warns and creation continues.
Because ji then cannot prove the head is the one it left,
a later failing hook keeps the workspace registration and directory instead of removing them.

Each qualifier there is doing work, and none of them adds up to a transaction:

- **Hook side effects are never undone.** ji removes the destination directory; what a hook did
  outside it stands.
- **Only a directory ji created is removed.** After proving the path absent,
  ji creates the destination directory itself and jj fills it.
  If `jj workspace add` fails, ji removes it only if it is still the same, empty directory,
  then removes any still-empty, unchanged parent directories it created.
  A replacement or a directory ji cannot verify is left alone and reported.
- **The source is touched only if it is still where ji left it**: same registered path, same
  revision. Otherwise ji leaves it alone and says so. If the step's identity could not be recorded,
  no source command is issued at all.
- **The step-forward revision survives if it has gained anything.** Restoring the source snapshots
  the working copy, so edits made in the meantime land in that revision and abandoning it would
  discard them. It is likewise kept if something descends from it, names it, or sits on it.
- **A failed unwind step is reported, not retried.** Whatever it could not undo is named in the
  error.

Past `jj workspace add` the two surfaces diverge deliberately: the CLI unwinds and stops, while the
TUI keeps the workspace and reports.

| Phase that fails                    | `ji new`                                          | TUI Create dialog                              |
| ----------------------------------- | ------------------------------------------------- | ---------------------------------------------- |
| anything through `jj workspace add` | unwind, stop                                      | unwind, stop                                   |
| bookmark                            | unwind, stop                                      | report, carry on                               |
| Git export                          | warn; later hook failure keeps workspace          | warn, continue                                 |
| hook variables                      | unwind, stop                                      | report; templates and both hook phases skipped |
| template files                      | unwind, stop                                      | report, carry on into both hook phases         |
| `[pre-start]`                       | unwind, stop — destination kept if the hook wrote | report; `[post-start]` still launches          |
| `[post-start]` launch               | reported; exit status unchanged                   | reported                                       |

Hook output and uncertain registration evidence can keep the destination during unwind. ji
inventories the destination after writing template files and compares it after a `[pre-start]`
failure: unchanged means the directory is removed and `ji new` can simply be run again, changed
means it is kept so the hook's output survives. The inventory is deliberately shallow — path, entry
type, size, modification time, symlink target — so a change of *mode* or of an extended attribute
alone, or a rewrite preserving both size and mtime, reads as no change. A tree too large to
inventory, or one ji could not walk, counts as changed.
[troubleshooting.md](troubleshooting.md#a-ji-new-failed-part-way-through) lists what can still be
left behind and how to clear it.

The **hook approval** and the **preflight** are the exceptions, and they come first for that reason.
Approval is ahead of everything because a decline must leave the repository untouched
([configuration.md](configuration.md#hook-approvals)).
It is also the one phase that can write outside the repository: an approval stays in the global
store even if a later phase fails.
Before the first snapshot, the preflight refuses the failures that are predictable from the
repository's current state: a workspace name already in use, anything already at the destination
path, and a destination whose last path component jj cannot use as a workspace name,
or uses only after escaping a control character in it.
A run that was never going to succeed therefore leaves nothing behind.
"Anything at the destination" includes a dangling symlink,
which is an entry even though following it finds nothing.

Two workspaces are snapshotted by ji, and they are not always the same one: the workspace `ji new`
was invoked from, and the workspace the new one branches from. Both snapshots are best-effort — a
failure is reported and creation continues, because the Finder-metadata capture reads the disk
regardless and a missed snapshot only shrinks the file list it works from. Neither is undone by the
unwind; they are ordinary repository operations.

A third workspace can be snapshotted, and not by ji: `jj workspace add` runs from the **repository
root**, and jj's own command setup may snapshot that workspace before it validates anything — so a
name collision is free only as far as ji's preflight, not as far as jj. ji runs the add there on
purpose. `jj workspace add` copies sparse patterns from the workspace it runs in, so moving the call
would silently change which files every new workspace materializes.

## Helper revisions and ji's descriptions

ji marks the revisions it creates with a bracketed prefix, so you can recognise them in `jj log` and
filter them out.

| Description            | What it is                                                                                |
| ---------------------- | ----------------------------------------------------------------------------------------- |
| `(ji::step-forward)`   | An empty revision ji adds so a workspace is not left sitting on another's tip             |
| `(ji::fast-forward) …` | The revision `transfer` creates when moving one workspace onto the other's effective head |
| `(ji::merge) …`        | A merge whose parents are the two effective heads                                         |
| `(ji::squash) …`       | Not a revision ji creates — a description on the **rewritten destination** of a squash    |

That last row matters. `jj squash` rewrites its destination, so the destination gets a new commit ID
while keeping its change ID; what ji does not do is create a separate helper revision for it. The
squash description is structured, preserving each original revision's text under its own heading.

The [`ji-author`](configuration.md#ji-author--string-optional) config key rewrites the author of the
revisions ji creates, keeping them out of `jj log --revision 'mine()'`. Its reach is narrower than
it sounds: it covers step-forward, fast-forward, and merge revisions, and **not** the working-copy
commit `jj workspace add` creates, the squash destination, rebased revisions, split results, or a
revision reached with `jj edit`.

## Bookmarks

Bookmarks in jj do not advance on their own when you create a revision, but they **do** follow a
revision that gets rewritten. Both halves matter for reading what ji does.

ji manages exactly one bookmark automatically per workspace: the **singular bookmark**, identified
by deriving a name from the `workspace-path` template and the workspace's actual name. Everything
else is left to you — with the caveat that jj may still retarget those bookmarks when their
revisions are rewritten, so "ji leaves them alone" describes ji's commands, not the outcome.

Two things are easy to conflate:

- **Creating a bookmark** — `ji new` *attempts* to create the bookmark you named. A name already in
  use is caught by the preflight, so the CLI refuses before creating anything; the TUI carries on
  and creates the workspace without the bookmark, reporting it. A failure at the bookmark step
  itself follows the surface table above: the CLI unwinds the whole creation, the TUI keeps the
  workspace and reports.
- **Being the singular bookmark** — decided later, by re-deriving the name from the template. Give
  `ji new` a custom `--path` and the bookmark it created may not satisfy that derivation, in which
  case it is not picked up by ji's automatic bookmark handling.

Automatic placement is likewise an attempt: when it fails, the failure is reported as a
post-operation error and the operation stands. The TUI close dialog can additionally advance or
delete non-singular bookmarks, which the CLI never does.

## Snapshotting and staleness

Nearly every jj command ji runs passes `--ignore-working-copy`, so it neither snapshots your working
copy nor writes it back. This is deliberate. ji is built to run in a repository where you, your
editor, and possibly a coding agent are all issuing jj commands, and a tool that snapshotted on
every read would fold half-finished edits into commits at unpredictable moments.

The exceptions are the points where a snapshot is load-bearing: the freshness probe when a dialog
opens, the gate before an operation executes, CLI entry, and the
[pre-execution protection pass](operations.md#pre-execution-protection-snapshot),
which snapshots attached workspaces in descendant-first order within the third-party and involved
groups. Third-party workspaces that are positively unattached or whose roots cannot be resolved are
skipped with an advisory that their pending edits were not captured; already-stale third parties are
skipped separately, while an unusable involved workspace or an indeterminate attachment check
inside a resolvable root aborts.
Commands that must read or write the working copy live,
such as `jj workspace add` and the merge step, snapshot inherently.

A workspace becomes **stale** when its own working-copy commit is rewritten from another workspace,
when an update was interrupted, or when the operation it was last updated to has been lost. Fix it
with `jj workspace update-stale` from that workspace, or with `u` in the TUI. ji reports any
workspace still stale after an operation, distinguishing one that was already stale from one the
operation staled unexpectedly.

## What each operation does to the graph

`src_eff` and `tgt_eff` are the effective heads.

| Operation                               | Result                                                                                                                                                                                   |
| --------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ji new`                                | New workspace whose working-copy commit is a child of the parent chosen above; source stepped forward in the non-trivial-head case                                                       |
| `ji switch`                             | Nothing — no revision is created or moved                                                                                                                                                |
| `ji sync`                               | Fast-forwards whichever side is behind, or merges if diverged; the side that was ahead is stepped forward, so neither workspace sits on the other's `@`. Both singular bookmarks advance |
| `transfer --method merge`               | Merge of `tgt_eff` and `src_eff`; both workspaces land on separate step-forward children of it                                                                                           |
| `transfer --method fast-forward-target` | Target moves onto a new `(ji::fast-forward)` child of `src_eff`; the source is stepped forward                                                                                           |
| `transfer --method fast-forward-source` | The mirror image                                                                                                                                                                         |
| `transfer --method rebase`              | The source's revisions are replayed onto `tgt_eff`, preserving their change IDs and their shape; the target is stepped forward                                                           |
| `transfer --method squash`              | The source's revisions are squashed into their first one, then merged with `tgt_eff`; both workspaces step forward                                                                       |
| `close --method merge`                  | Source forgotten; target's `@` **is** the merge — no step-forward                                                                                                                        |
| `close --method squash`                 | Source forgotten; its revisions squashed, then merged; target's `@` is the merge                                                                                                         |
| `close --method fast-forward`           | Source forgotten; target's `@` moves onto `src_eff` with `jj edit`, creating nothing                                                                                                     |
| `close --method detach`                 | Source forgotten; its revisions stay in the graph, reachable as an anonymous branch unless a bookmark still names them. Unreferenced trivial heads are abandoned                         |
| `close --method abandon`                | Source forgotten and its revisions abandoned, capped at 50; the singular bookmark is deleted                                                                                             |

"Fast-forward" is ji's label, borrowed from git. It is not jj command terminology — the word does
not appear in jj's documentation — and it means something slightly different on each surface above.

For the diagrams and the jj command sequences behind each of these, see
[operations.md](operations.md).

## Safety boundaries and side effects

Most of what follows is an exception, so read it as a set of boundaries rather than a set of
promises.

**ji's own jj commands never touch a remote.** ji never fetches and never pushes.
Your hooks are a different matter — see below.

**Your jj aliases stay out of ji's queries.**
ji runs its machine queries with `JJ_CONFIG` empty, so template and revset aliases in your user and
system config cannot redefine them.
Your repository-level and workspace-level jj config cannot be left out that way.
When opening the repository, ji checks the repository's and the `default` workspace's config for
aliases that redefine names its queries use, such as `empty` or `roots()`.
During sync, close, and transfer, it also checks the listed workspaces' config; see
[troubleshooting](troubleshooting.md#a-jj-alias-redefines-a-name-ji-relies-on).
Everything that changes the repository still runs with your full config, so your identity,
signing, and `immutable_heads()` apply.
Those commands receive exact change ids, commit ids, or `name@`, and the TUI graph renders with your
`templates.log` and `revsets.log`.
A few other reads follow your config on purpose: operation details, shortened change ids, the
revset you give `ji new --revision`, and the prediction of the description `jj new` writes.

**Hooks are arbitrary code, gated by approval.** `[pre-start]` and `[post-start]` entries run
through `sh -c`, and `.config/ji.toml` is checked into the repository — so a hook runs only after
you have seen its exact text and approved it for that repository, and editing it asks again. What
the gate gives you is a look before anything runs, not a judgement about what the command does: an
approved hook can still contain any `jj git push` it likes. See
[hook approvals](configuration.md#hook-approvals). Values substituted into a hook *are*
shell-quoted, so a workspace path or bookmark name containing whitespace or metacharacters cannot
change how the command parses — but that protects the shell ji invokes, not one the hook starts
itself. A substituted value is also never rescanned, so a value containing `{{ … }}`-looking text is
inserted literally rather than expanded again. File templates are substituted verbatim; they are
file contents, not command lines.

**Revision content is not discarded outside `--method abandon` — but revisions are.** The squash
methods move your changes into another revision first: jj removes the destination from the source
set, rewrites it with the combined content, and abandons each remaining source once it is empty.
Cleanup abandons only revisions ji has classified as trivial.

**Undo does not reverse everything an operation did.** `Z` and `Y` work by recording the operation
log's head before and after a TUI action and running `jj op restore` — which restores jj's state and
nothing else. Deleted workspace directories, generated template files, restored xattrs, completed
hook side effects, and background processes are all outside it. The delete-files step is not
recorded in ji's action history at all, so undo cannot reach it. Nor is a hook approval, which is
stored outside the repository entirely — `Z` cannot withdraw one. And where jj operations happened
outside ji between the recorded points, restoring will revert those too.

After a close, `Z` restores the workspace's registration and recorded path,
but not its Git worktree.
If the directory still exists, run `jj git colocation enable` inside it to recreate the worktree.

**Multi-step operations are not atomic.** Close forgets the source workspace before it merges,
squashes, or edits; transfer and sync create and rewrite revisions before their bookmark and
staleness steps. A failure part-way leaves the earlier steps done.
The recovery hint gives `jj op restore <op>` for the operation before the command's first mutation,
after its protection snapshots, or points to `jj op log` if the operation log had diverged.
[operations.md](operations.md#failure-boundaries) gives the boundary for each method. `ji new` is
the one that tries to clean up after itself — best-effort, not atomic, and with residue it names
rather than hides.
