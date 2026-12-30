# Operations

`ji sync`, `ji transfer`, and `ji close` are the three commands that combine two workspaces. This
page covers how ji detects the sync state, what each concrete method does, and the jj commands
behind it. For the model these rest on — effective heads, fork points, helper revisions — read
[concepts.md](concepts.md) first.

- [Terminology](#terminology)
- [Reading the command sequences](#reading-the-command-sequences)
- [Sync state detection](#sync-state-detection)
- [Adaptive resolution](#adaptive-resolution)
- [`ji sync`](#ji-sync)
- [Transfer methods](#transfer-methods)
- [Close methods](#close-methods)
- [Bookmark actions on close](#bookmark-actions-on-close)
- [Failure boundaries](#failure-boundaries)
- [Post-operation behavior](#post-operation-behavior)

## Terminology

Definitions, in the form this page uses them. [concepts.md](concepts.md) explains the model behind
them.

- **Default workspace** — the workspace at the repository root, named `default`. ji treats it as the
  integration point: `transfer` and `sync` default their `target` argument to it, and `close` does
  so only with `--source`. A bare non-disposal `ji close` requires an explicit target. (`default@`
  is a revset naming that workspace's working-copy commit — a revision, not the workspace.)

- **Source** / **target** — the source is the workspace the operation runs *from* (the one
  containing the current directory, unless `--source` overrides); the target is the workspace it
  runs *against*. By convention source is a feature workspace and target is `default`.

- **Step-forward commit** — an empty revision ji inserts on a workspace's `@` so that workspace is
  not left sitting on another's tip. Description: `(ji::step-forward)`.

- **Trivial head** — a graph head that is empty (no file changes), single-parent (not a merge), and
  trivially described. A description is trivial if it is empty, contains no whitespace (any single
  unbroken token), is a single line starting `(ji::`, or matches jj's configured
  `templates.new_description` exactly. Note the second rule: a revision described `wip` is trivial.
  Step-forward and `(ji::fast-forward)` revisions are trivial by this definition.

- **Effective head** — the revision ji treats as a workspace's real tip, looking past trivial
  revisions. One definition, used for planning and for bookmark placement alike; see
  [concepts.md](concepts.md#how-the-effective-head-is-computed). `src_eff` / `tgt_eff` in the
  diagrams and command sequences mean that value.

- **Selected fork point** — `latest(fork_point(src_eff | tgt_eff))` over the two effective
  heads. `fork_point()` may return several incomparable common ancestors and `latest()`
  picks one by committer timestamp, so this is a chosen common ancestor rather than *the* last
  common ancestor. Written `lca` in the diagrams and command sequences.

- **Singular bookmark** — the bookmark ji manages automatically for a workspace, identified by
  deriving a name from the `workspace-path` template and the workspace's actual name. `ji new`
  attempts to create the bookmark you asked for; whether that bookmark then satisfies the derivation
  is a separate question — a custom `--path` can make it not.

- **Adaptive method** — `--method adaptive` (the default for `close` and `transfer`). ji inspects
  the [sync state](#sync-state-detection) and dispatches to a concrete method.

- **Disposal method** — a close method that does not require a target: `detach` and `abandon`. Both
  forget the source workspace. `abandon` also discards its own revisions.

## Reading the command sequences

In the diagrams, `src_eff` / `tgt_eff` are the effective heads, `src_at` / `tgt_at` are the actual
`@`, `lca` is the selected fork point, and `{src}` / `{tgt}` are the workspace names.
`[{ws}] jj ...` means the command runs with that workspace's directory as its working directory.

**The command sequences are condensed.** They omit `--ignore-working-copy` (see below) and some
checks and cleanup steps. For example, `jj abandon -- {src_trivial} {tgt_trivial}` stands for
separate cleanup passes. After sync, transfer, or close, ji checks each workspace's former trivial
heads in order, starting at the tip.
Cleanup stops on that side at the first local bookmark, divergent change ID,
or revision that is a workspace's working-copy commit or one of its ancestors.
[Close with abandon](#close-abandon) uses a different rule.

### A note on `--ignore-working-copy`

Most `jj` commands ji runs as part of these operations — `jj squash`, `jj rebase`, `jj abandon`,
`jj bookmark set`, `jj workspace forget`, `jj log` reads — pass `--ignore-working-copy`, so jj
neither snapshots the working copy nor writes it out on each call. The deliberate exceptions are:

- **Explicit `jj util snapshot` calls** that capture pending edits at defined points: the entry/gate
  snapshot of the involved workspaces, the
  [pre-execution protection snapshot](#pre-execution-protection-snapshot) of attached workspaces,
  the snapshot before `jj workspace forget`, and the target snapshot ahead of the transfer merge
  variants.
  Close relies on a live `jj new` to snapshot the merge target.
  A creation unwind forgets the workspace without snapshotting it.
- **Commands that must read or write the working copy live** (auto-snapshot inherent): the
  merge-commit creation in the source/target workspace, `jj describe` to preserve an empty merge,
  `jj workspace add`, `jj workspace update-stale`, and the live `jj status`/`jj log` staleness and
  safety probes.

The command sequences below omit the `--ignore-working-copy` flag for readability; the authoritative
classification of every call is the snapshot-policy census in `src/jujutsu.rs`.

### Pre-execution protection snapshot

Immediately before executing, every mutating operation (sync, close, transfer) re-lists the
workspaces and checks whether each root is attached to this repository.
The involved source/target must still resolve to the paths the plan was built against;
a mismatch aborts with "repo changed, please retry".

A positively unattached third-party workspace is skipped with an advisory naming the workspace, its
repository pointer when available, the cause, and the repair. This includes a missing root, missing
`.jj` directory, missing or invalid `.jj/repo` entry, a dangling pointer, a reference to a
non-directory, or a reference to a different repository directory. The advisory is reported whether
the operation succeeds or fails: ji could not capture pending edits there, and although its files
are untouched, the operation may rewrite its revisions and leave manual reconciliation necessary.
See [repair guidance](troubleshooting.md#was-skipped-by-this-operations-protection-snapshot).

One exception does not require proof of non-attachment:
third-party roots that cannot be resolved are also skipped, with the path and OS error reported.
The same applies when jj supplies no recorded or renderable path.
Neither proves the directory missing or unattached.
For an involved workspace, any of these states is fatal.
An I/O error inside a resolvable root, such as a permission failure or symlink loop in `.jj`
or `.jj/repo`, still aborts the operation.

ji snapshots the attached workspaces to capture pending edits before a rebase: third parties first
and the involved source/target last, with descendant-first ordering within each group. A jj-stale
third-party workspace is skipped separately; its edits belong to the `jj workspace update-stale`
workflow. All other snapshot failures abort the operation. Afterwards ji
[checks the operation log and the plan again](#operation-log-validation) before making the planned
change.

Each later step re-checks the workspaces it acts on:
snapshots, trailing `update-stale`, Finder-metadata restore, and the post-operation staleness scan.
ji refuses to act on a workspace that stops belonging to this repository,
or whose directory is replaced, even by another workspace of the same repository at the same path.

## Sync state detection

Before running a close/transfer/sync operation, ji computes a `SyncModeInfo` (the internal type
name; this page says *sync state*) by:

1. Resolving each workspace's effective head.
2. Finding the selected fork point of the two.
3. Comparing each effective head to it.
4. Recording the current operation head for later validation.

Step 1 is not one `jj log` per workspace. When `@` is a trivial graph head, ji walks backwards
through consecutive trivial revisions, one `jj log` per step up to ten, and each step's
trivial-description test can add a `jj config get templates.new_description` plus a further `jj log`
to render it. Resolution may therefore take a handful of queries per workspace.

The sync state is two booleans — whether each effective head sits at the selected fork point:

| Sync state   | Source at fork point | Target at fork point | Meaning                                   |
| ------------ | -------------------- | -------------------- | ----------------------------------------- |
| `InSync`     | yes                  | yes                  | Neither side has new work — nothing to do |
| `SourceOnly` | no                   | yes                  | Only the source has new work              |
| `TargetOnly` | yes                  | no                   | Only the target has new work              |
| `Diverged`   | no                   | no                   | Both have new work since they last agreed |

`Diverged` describes two workspaces. It is unrelated to jj's *divergent change*, which is one change
ID with more than one visible commit.

### Operation-log validation

ji checks the operation log at two points.

1. **Before the protection snapshots**, ji compares the current operation head with the one recorded
   during sync state detection. On any movement, close and transfer stop with
   `repo changed, please retry`. Sync can continue if it detects the same plan again, including the
   singular bookmarks and their destinations.
2. **During [protection](#pre-execution-protection-snapshot)**, jj can record both snapshots and
   `export git refs` operations. ji ignores those when checking the log after the snapshots. Any
   other intervening operation, including a Git import, makes it refuse. The workspaces, bookmarks,
   and plan must still match. Detach and abandon check the source directly.

## Adaptive resolution

**Adaptive transfer** (`ji transfer --method adaptive`):

| Sync state   | Concrete method                                             |
| ------------ | ----------------------------------------------------------- |
| `SourceOnly` | `fast-forward-target`                                       |
| `TargetOnly` | `fast-forward-source`                                       |
| `Diverged`   | `merge`                                                     |
| `InSync`     | errors: `adaptive merge unavailable for current sync state` |

**Adaptive close** (`ji close <target> --method adaptive`):

| Sync state   | Concrete method                                             |
| ------------ | ----------------------------------------------------------- |
| `SourceOnly` | `fast-forward`                                              |
| `Diverged`   | `merge`                                                     |
| `TargetOnly` | errors: `adaptive close unavailable for current sync state` |
| `InSync`     | errors: `adaptive close unavailable for current sync state` |

(`TargetOnly` is an error for close because the source has no new work to move into the target —
there is nothing to close.)

## `ji sync`

```console
ji sync [TARGET] [--source <SOURCE>]
```

`ji sync` converges two workspaces; both remain open. It has no `--method` flag — the strategy
follows from the [sync state](#sync-state-detection):

| Sync state   | Action                                                                                                                 |
| ------------ | ---------------------------------------------------------------------------------------------------------------------- |
| `InSync`     | no-op, prints `(ji)::sync already in sync`                                                                             |
| `SourceOnly` | fast-forward the target to the source's effective head, then step the source forward                                   |
| `TargetOnly` | fast-forward the source to the target's effective head, then step the target forward                                   |
| `Diverged`   | create a merge in the source workspace with both effective heads as parents, then step both workspaces forward past it |

In the `Diverged` case neither workspace ends up *on* the merge: both land on their own step-forward
child of it.

For the command sequences and diagrams, see the corresponding transfer methods —
[fast-forward-target](#transfer-fast-forward-target),
[fast-forward-source](#transfer-fast-forward-source), [merge](#transfer-merge). Sync steps the
*ahead* side forward once the behind side has caught up, so neither workspace is left sitting on the
other's `@`. A failure there is a post-operation error: the sync stands, but it exits non-zero.

Afterwards both singular bookmarks are placed on the destinations planned before the sync ran — the
ahead side's effective head when one side was behind, the merge when they had diverged. See
[the destination table](#singular-bookmark-automatic-behavior). Failures there, and in the cleanup
that follows, are post-operation errors: the sync stands and `ji sync` exits non-zero.

---

## Transfer methods

`ji transfer` reconciles two workspaces; both remain open. Adaptive picks a concrete method from the
sync state; you can also pass a concrete method explicitly.

### What "Available in" means

Each method below carries an **Available in** line. It describes the states in which the method is
*well defined* — the ones where it does something sensible — and, where relevant, which states cause
the TUI to offer it or adaptive to choose it.

It does **not** describe parser validation. The CLI accepts any `--method` value in any state; only
the TUI filters the list it offers you. Forcing a method outside its well-defined states is allowed
and occasionally what you want, but it can move a workspace backwards and leave its newer work
reachable only as an anonymous branch. Where that applies, the method says so.

[Squash](#transfer-squash) requires revisions of the source's own, even when forced.

### Transfer: merge

```console
ji transfer [target] --method merge
```

Create a merge commit whose parents are the two effective heads, then step both workspaces forward
past the merge.

**Available in:** any non-`InSync` state. Adaptive chooses it when the sync state is `Diverged`.

**Commands:**

```console
[{src}] jj new -m "(ji::merge) {src}@{src_eff} + {tgt}@{tgt_eff}" -- {src_eff} {tgt_eff}
[{src}] jj new -m "(ji::step-forward)"
[{tgt}] jj new -m "(ji::step-forward)" -- {merge_id}
jj abandon -- {src_trivial} {tgt_trivial}   # only the trivials that existed pre-op
```

**Diagram:**

```text
| INITIAL |  t@: A → B → C
|  STATE  |  s@: ↳ X → Y → Z

                         @
t@:  A → B → C ----↘   ↗ Nt
       ↘             M
s@:      X → Y → Z ↗   ↘ Ns
                         @
```

`M` is a merge commit with parents `tgt_eff` (`C`) and `src_eff` (`Z`). `src@` lands at `Ns` and
`tgt@` at `Nt` — both step-forward commits that are children of `M`. The chiasma shape shows the two
chains converging into `M` and then fanning out to separate step-forward commits so neither
workspace sits on the merge itself.

### Transfer: fast-forward-target

```console
ji transfer [target] --method fast-forward-target
```

Fast-forward the target to the source's effective head. The source is stepped forward so that the
two workspaces do not share `@`.

**Available in:** any non-`InSync` state. Adaptive chooses it when the sync state is `SourceOnly`.
Forcing it in `TargetOnly` or `Diverged` leaves the target's previous revisions reachable only as an
anonymous branch (not forcibly removed — just no longer reachable from `tgt@`).

**Commands:**

```console
[{tgt}] jj new -m "(ji::fast-forward) {tgt}@ to {src}@{src_eff}" -- {src_eff}
jj abandon -- {tgt_trivial}             # only if the target had a trivial head pre-op
[{src}] jj new -m "(ji::step-forward)"  # skipped if src@ is already a trivial head
```

**Diagram:**

```text
| INITIAL |  t@: A → B → C
|  STATE  |  s@: ↳ X → Y → Z

                     @
t@:  A → X → Y → Z → Nt
s@:              ↳ Ns
                   @
```

`Nt` is the `(ji::fast-forward)` commit created by `operations::fast_forward` on top of `src_eff`
(`Z`); target's `@` lands at `Nt`. `Ns` is the step-forward commit created by `step_head` on the
source side, also a child of `Z`. `Nt` and `Ns` are siblings under `Z`. The target's old chain
(`A → B → C`) is no longer reachable from `tgt@`.

### Transfer: fast-forward-source

```console
ji transfer [target] --method fast-forward-source
```

Mirror of `fast-forward-target`: fast-forward the source to the target's effective head, then step
the target forward. Adaptive chooses it when the sync state is `TargetOnly`. Forcing it in
`SourceOnly` or `Diverged` leaves the source's previous revisions reachable only as an anonymous
branch.

**Commands:**

```console
[{src}] jj new -m "(ji::fast-forward) {src}@ to {tgt}@{tgt_eff}" -- {tgt_eff}
jj abandon -- {src_trivial}             # only if the source had a trivial head pre-op
[{tgt}] jj new -m "(ji::step-forward)"  # skipped if tgt@ is already a trivial head
```

**Diagram:** mirror of [`fast-forward-target`](#transfer-fast-forward-target) with `src` and `tgt`
swapped.

### Transfer: rebase

```console
ji transfer [target] --method rebase
```

Replay the source's revisions onto the target's effective head. Only the target is stepped forward;
the source stays at the rebased position of its original effective head.

Rebase preserves forks in the source's history.

**Available in:** `SourceOnly` or `Diverged`. `InSync` and `TargetOnly` have nothing on the source
side to rebase. Never chosen by adaptive; ask for it explicitly.

**Commands:**

```console
# Change IDs from roots({lca}..{src_eff})
jj rebase --source "{id1} | ... | {idN}" --onto {tgt_eff}
[{tgt}] jj new -m "(ji::step-forward)"   # skipped if tgt@ is already a trivial head
```

ji resolves `roots({lca}..{src_eff})` to the earliest revisions in that set.
`jj rebase --source` moves those revisions **and all their descendants** onto `tgt_eff`.
This can move a third workspace's working-copy commit and leave it stale.
It can also move commits of a workspace the source was built on.

**Diagram:**

```text
| INITIAL |  t@: A → B → C
|  STATE  |  s@: ↳ X → Y → Z

                 @
t@:  A → B → C → N
s@:          ↳ X' → Y' → Z'
                         @
```

After: the source chain is replayed on top of `C` (`tgt_eff`). `src@` is at `Z'` (the rebased tip;
change IDs `X`, `Y`, `Z` are preserved, commit IDs change — hence the primes). `tgt@` is `N`, a
step-forward commit branching from `C` — a sibling of `X'`, *not* a descendant of `Z'`. The `↳`
aligns under `C` to mark where the rebased chain attaches.

### Transfer: squash

```console
ji transfer [target] --method squash
```

Squash the source's own revisions into one, merge that with the target's effective head, and step
both workspaces forward.

**Available in** `SourceOnly` or `Diverged` if the source has revisions of its own.
Adaptive never chooses squash.
The [TUI](tui.md#close-and-transfer) also checks for forks.

Start with `lca..src_eff` and exclude every other workspace's working-copy commit and its ancestors.
If nothing remains, ji refuses during planning.
This can happen even in `Diverged` if a third workspace uses all the source's revisions.

**Commands:**

```console
[{tgt}] jj util snapshot
# The source's own change IDs, including X, newest first
jj squash --from "{id1} | {id2} | ... | {idN}" --into {X} --message "(ji::squash) ..."
[{src}] jj new -m "(ji::merge) {src}@{X} + {tgt}@{tgt_eff}" -- {X} {tgt_eff}
[{src}] jj new -m "(ji::step-forward)"
[{tgt}] jj new -m "(ji::step-forward)" -- {merge_id}
jj abandon -- {src_trivial} {tgt_trivial}    # only the trivials that existed pre-op
```

ji chooses `X` from the remaining revisions. Normally it takes `latest(roots(…))`, the root with the
latest committer timestamp. On a linear run that is the oldest revision. If the source merged in
another workspace's work above that root, ji uses `src_eff`, the newest revision, to keep the merge.
In that case jj moves other bookmarks on the folded revisions to their parents.

`X` keeps its change ID. jj excludes it from `--from` and abandons the revisions folded into it.
When revisions are combined, the squash message includes each original description under its own
heading.

**Diagram:**

```text
| INITIAL |  t@: A → B → C
|  STATE  |  s@: ↳ X → Y → Z

                     @
t@:  A → B → C ↘   ↗ Nt
       ↘         M
s@:      X* ---↗ ↳ Ns
                   @
```

`X*` has change ID `X` (preserved) and contains the combined content of `X`, `Y`, `Z`. `M` is a
merge commit with parents `X*` and `tgt_eff` (`C`); both `tgt@` and `src@` step forward to siblings
under `M` (`Nt` and `Ns` respectively). The `↘` from `A` shows where the original source chain
branched off; the `---↗` from `X*` and `↘` from `C` meet at `M`.

### Transfer: adaptive

```console
ji transfer [target] --method adaptive     # default
```

See [adaptive resolution](#adaptive-resolution). Resolves to `fast-forward-target`,
`fast-forward-source`, or `merge` based on the sync state.

---

## Close methods

**Close forgets the source before it merges, squashes, or edits.** The disposal methods skip
integration. [Detach](#close-detach) keeps the work and [abandon](#close-abandon) discards the
source's own revisions.

For merge, squash, fast-forward, adaptive, and detach, ji checks that the source still has the
planned effective head and only trivial revisions above it.
If ji detects a move or new work above that head before `jj workspace forget`,
it stops with `please retry`.
If ji detects the change after forgetting the source, it stops and
[explains how to restore the registration](troubleshooting.md#close-stopped-after-forgetting-the-workspace).
A file saved after the last snapshot can still be lost with
[file deletion](#delete-files-close-only).

If the source is on an empty, undescribed merge that jj would discard,
ji adds a [merge description](concepts.md#helper-revisions-and-jis-descriptions)
before forgetting the source.
The command sequences below omit that conditional step.

### Close: merge

```console
ji close <target> --method merge
```

Forget the source, then create a merge commit in the target workspace whose parents are the two
effective heads. Unlike `transfer --method merge`, there is no step-forward after the merge — the
target's `@` is exactly the merge commit.

**Available in:** any non-`InSync` state. Adaptive close chooses it when the sync state is
`Diverged`.

**Commands:**

```console
[{src}] jj util snapshot                                  # capture pending edits
jj workspace forget -- {src_name}
[{tgt}] jj new -m "(ji::merge) {src}@{src_eff} + {tgt}@{tgt_eff}" -- {src_eff} {tgt_eff}
jj abandon -- {src_trivial} {tgt_trivial}                 # only the trivials that existed pre-op
```

ji snapshots pending edits in the source before forgetting it.
The target's `jj new` also runs with the working copy active.

**Diagram:**

```text
| INITIAL |  t@: A → B → C
|  STATE  |  s@: ↳ X → Y → Z

                   @
t@:  A → B → C  →  M
     ↳ X → Y → Z ↗
```

`M` has parents `src_eff` (`Z`) and `tgt_eff` (`C`).
The target stays on `M` and the source's revisions remain in the graph.

### Close: squash

```console
ji close <target> --method squash
```

Forget the source, squash its own revisions into `X`, then merge `X` with the target.
The target stays on the merge.
The source's singular bookmark lands on `X`.

**Available in** `SourceOnly` or `Diverged`, with the
[same selection as transfer](#transfer-squash).
ji chooses `X` from the revisions no other workspace uses.
If there are none, ji stops before forgetting the source.
It checks the selection again before squashing.

**Commands:**

```console
[{src}] jj util snapshot
jj workspace forget -- {src_name}
jj squash --from "{id1} | {id2} | ... | {idN}" --into {X} --message "(ji::squash) ..."
[{tgt}] jj new -m "(ji::merge) {src}@{X} + {tgt}@{tgt_eff}" -- {X} {tgt_eff}
jj abandon -- {src_trivial} {tgt_trivial}   # only the trivials that existed pre-op
```

**Diagram:**

```text
| INITIAL |  t@: A → B → C
|  STATE  |  s@: ↳ X → Y → Z

                 @
t@:  A → B → C → M
     ↳ X* -----↗
```

`X*` has change ID `X` (preserved) and contains the combined content of `X`, `Y`, `Z`. `M` has
parents `X*` and `tgt_eff` (`C`); `tgt@` is exactly `M`. The `-----↗` connects `X*` to the merge.
The source workspace is forgotten.

### Close: fast-forward

```console
ji close <target> --method fast-forward
```

Forget the source, then fast-forward the target to the source's effective head.

**Available in:** `SourceOnly` is the well-defined case — the source has work and the target sits at
the selected fork point. This is what adaptive close chooses there. Forcing it in `TargetOnly` or
`Diverged` moves the target **backwards**, off its own newer revisions: those are not removed, but
they are no longer reachable from `tgt@` and survive only as an anonymous branch, or under a
bookmark if one still names them.

**Commands:**

```console
[{src}] jj util snapshot
jj workspace forget -- {src_name}
[{tgt}] jj edit {src_eff}
jj abandon -- {tgt_trivial}                 # only if the target had a trivial head pre-op
```

Unlike `transfer --method fast-forward-target`, there is no new `(ji::fast-forward)` commit. Because
the source is being forgotten, `tgt@` can land directly on `src_eff` with `jj edit` — no need for a
fresh leaf to keep the two workspaces off the same `@`.

**Diagram (typical case: target at the selected fork point):**

```text
| INITIAL |  t@: A
|  STATE  |  s@: ↳ X → Y → Z

                 @
t@:  A → X → Y → Z
```

`tgt@` is exactly `Z` (= `src_eff`) after the operation — `jj edit` reassigns the working-copy
commit without creating a revision. The target's previous `@` (at `A`) is subject to
[trivial-head cleanup](#reading-the-command-sequences). The source workspace is forgotten.

### Close: detach

```console
ji close --method detach
```

Forget the source workspace and keep its work. After applying the bookmark policy, ji
[cleans up](#reading-the-command-sequences) the trivial heads above the effective head, including
empty, undescribed revisions. A local bookmark, a divergent change, or a workspace using a revision
stops the walk.

**Available in:** any sync state. No target is required — one you pass is resolved (an unknown name
errors) but unused.

Detach resolves `{src_eff}` while planning, independently of the sync state — it is reachable when
that state cannot be determined at all — and freezes it. The workspace is about to stop existing, so
there is nothing to recompute against afterwards.

**Commands:**

```console
[{src}] jj util snapshot
jj workspace forget -- {src_name}
jj bookmark set --revision {src_eff} -- {singular_bookmark}  # if needed
jj abandon -- {trivial_head}                                 # once per eligible head
```

**Diagram:**

```text
| INITIAL |  t@: A → B → C
|  STATE  |  s@: ↳ X → Y → Z

            @
t@: A → B → C    (unchanged)
s@: ↳ X → Y → Z
              @
```

The source revisions `X → Y → Z` remain reachable as a branch off `A`.
The `s@` row shows the surviving revisions.
The `@` below `Z` marks the source's last position before ji forgot the workspace.

### Close: abandon

```console
ji close --method abandon
```

Forget the source and discard its own revisions.
ji starts with `default@.."<source>"@` and excludes every other registered workspace's
working-copy commit and its ancestors.
A registration protects those revisions even if the workspace directory is missing.
The remaining set can include several lines of work.

Available in any sync state, without a target.

Before forgetting the source, ji compares the current set of change IDs with the plan.
If the set changed, for example because another workspace moved onto a revision,
ji stops with `please retry`.
It also refuses if any selected revision has undescribed work or the set exceeds
[50 revisions](troubleshooting.md#ji-close---method-abandon-refuses-safety-cap).

**Commands:**

```console
[{src}] jj util snapshot
jj workspace forget -- {src_name}
jj abandon -- {rev1} {rev2} ... {revN}   # one call for all remaining IDs, if any
```

After forgetting the source workspace, ji checks whether another workspace now uses those revisions.
It keeps and names any newly shared revisions, abandons the rest, and exits non-zero if it kept any.
If the check fails, ji keeps all the revisions, leaves the bookmarks alone, and exits non-zero.
Otherwise, a bookmark does not stop `jj abandon`.

**Diagram:**

```text
| INITIAL |  t@: A → B → C
|  STATE  |  s@: ↳ X → Y → Z

            @
t@: A → B → C    (unchanged)
```

### Close: adaptive

```console
ji close <target> --method adaptive     # default
```

See [adaptive resolution](#adaptive-resolution). Resolves to `fast-forward` or `merge` based on the
sync state. `InSync` and `TargetOnly` are unavailable.

---

## Bookmark actions on close

When ji deletes a bookmark, it matches the exact name, even if it contains pattern characters.
ji handles two groups of bookmarks on close.

- **Singular bookmark** — the one ji manages automatically, identified by deriving a name from the
  `workspace-path` template and the workspace's actual name. See the table below.
- **Non-singular bookmarks** — every other bookmark on the workspace.

Placement is an **attempt**. It runs after the operation has already changed the graph; a failure
there is reported as a post-operation error and the operation still stands. Planning is different:
the destinations below are decided *before* anything is mutated, and a planning failure — a
conflicted or ambiguous singular bookmark, a forced squash with no revisions to squash — stops the
operation before it starts.

### Singular bookmark, automatic behavior

**Destinations are decided before the operation runs, and placement uses them verbatim.**
Each one is a change ID chosen from the pre-operation state; ji does not recompute an effective head
afterwards and place on whatever it finds. `S` and `T` below are the source's and target's
pre-operation effective heads — not `@`, which after most operations is a trivial step-forward or
fast-forward revision.

| Operation                                  | Source singular bookmark               | Target singular bookmark |
| ------------------------------------------ | -------------------------------------- | ------------------------ |
| `ji sync` — source ahead                   | `S`                                    | `S`                      |
| `ji sync` — target ahead                   | `T`                                    | `T`                      |
| `ji sync` — diverged                       | the merge                              | the merge                |
| `ji sync` — already in sync                | not touched                            | not touched              |
| `ji transfer --method fast-forward-target` | `S`                                    | `S`                      |
| `ji transfer --method fast-forward-source` | `T`                                    | `T`                      |
| `ji transfer --method merge`               | the merge                              | the merge                |
| `ji transfer --method squash`              | the merge                              | the merge                |
| `ji transfer --method rebase`              | `S`                                    | `T`                      |
| `ji close --method merge`                  | `S`                                    | the merge                |
| `ji close --method squash`                 | [squash destination](#transfer-squash) | the merge                |
| `ji close --method fast-forward`           | `S`                                    | `S`                      |
| `ji close --method detach`                 | `S`                                    | not touched              |
| `ji close --method abandon`                | **deleted**                            | not touched              |

**Squash-close** keeps the change ID of the revision squashed into.
**Detach** uses the effective head ji selected before forgetting the source.

"Exact" here means *this stable change ID, resolved uniquely at the moment of placement* — not an
immutable commit. Rebase and squash rewrite commits while preserving change IDs, and the bookmark is
meant to follow. Placement proves the destination still names exactly one visible commit
immediately before moving the bookmark; a destination that has become divergent fails the placement
rather than falling back to something plausible. A bookmark that has disappeared since planning is
reported, not recreated.

Freezing the destination changes where a bookmark lands in a bounded set of cases, all of them ones
where a post-operation recomputation would have walked somewhere else: an interior revision that a
later trivial child would make the walk skip, a trivial chain at the walk's depth limit, a rebase
that changes both graph-head status and emptiness, and a merge whose parents deduplicate to one.
Predicting those would mean simulating the mutation; freezing the planned value is what lets the
preview name the revision the placement uses.

### Non-singular bookmarks

The **TUI** close dialog exposes a per-close bookmark action for non-singular bookmarks (cycled with
`b`):

| Action               | Effect                                                                   |
| -------------------- | ------------------------------------------------------------------------ |
| `NoAction` (default) | Leave the bookmarks in place                                             |
| `Advance`            | Move every affected bookmark to the target's **pre-operation** change ID |
| `Delete`             | Delete every affected bookmark                                           |

`Advance` uses the change ID the target had when the dialog was built — not its final `@`, and not
either effective head. That is a different destination from the automatic singular-bookmark handling
above, so the two do not necessarily land on the same revision.

The lists can overlap. Only the *source's* singular bookmark is filtered out of the manual list; a
name that is the **target's** singular bookmark can legitimately also be a bookmark you selected,
and dropping it would discard your action. Manual processing runs after automatic placement, so in
that overlap the manual action lands last — but only `Advance` and `Delete` change anything;
`NoAction` overrides nothing and leaves the automatic placement standing.

The **CLI** (`ji close`) issues no advance or delete command for non-singular bookmarks — there is
no flag for it. That is a statement about ji's commands, not about the outcome: jj moves a bookmark
itself when the revision it points to is rewritten. To place them deliberately from a script, run
`jj bookmark set` / `jj bookmark delete` after `ji close` returns.

---

## Post-operation behavior

### Export to Git

After dispatching its own mutations with `--ignore-working-copy`, ji runs `jj git export`
if jj reports that the anchor workspace is colocated with Git.
This covers bookmark creation, movement and deletion, rebase, squash, abandon, forget,
and workspace `new` and `metaedit` calls.
A refusal before dispatch requests no export, and a non-colocated anchor requests none.
An error after dispatch still reaches the export step, since a failed command can change refs.

Export runs after the operation's mutations and freshness gates, before its head checkpoint.
In the TUI it is part of the action's undo span, including a partially successful bookmark batch.
Creation exports after attempting the bookmark and before hooks,
and exports any further mutations from its unwind before returning.
jj's successful warning lines appear with a `jj:` prefix, including refs it cannot export.
A failed export warns on an otherwise successful operation,
or adds context while preserving the original operation error; it does not roll back the operation.

Live commands retain jj's own export rules:
snapshots, staleness probes, `workspace add`, `update-stale`, operation restore, and split.
A live command in a non-colocated workspace of a colocated repository can change refs
that reach Git at the next jj command run in a colocated workspace.

### Staleness resolution

Because ji runs most jj calls with `--ignore-working-copy` (see
[the note above](#a-note-on---ignore-working-copy)), workspaces in the repository can end up stale
when ji rewrites shared state. Pending edits are protected subject to the exceptions in the
[pre-execution protection snapshot](#pre-execution-protection-snapshot); for the staleness itself,
each operation does two things:

1. **Update the workspaces it directly touched.** Transfer and sync call `jj workspace update-stale`
   on both source and target after the operation. Close variants that keep the target (`merge`,
   `squash`, `fast-forward`) call it on the target only. Disposal variants (`detach`,
   `abandon`) don't call it — the source is being forgotten, and the target is unchanged. Close and
   transfer additionally resolve third-party workspaces that the rewrite was predicted to stale —
   except workspaces skipped as unattached or with an unavailable root,
   and workspaces that were already stale before the operation
   (those are left to the user's `update-stale` workflow).

2. **Report workspaces that remain stale.** The pre-operation baseline is the set of workspaces the
   protection snapshot skipped as already stale;
   after the operation, the workspaces assessed as attached are re-checked before probing staleness.
   A workspace whose attachment or directory identity has changed is reported without probing it.
   Any workspace still stale at the end is reported:

   - `(was already stale)` if it was stale before the operation started.
   - `(unexpected)` if it became stale as a side effect of this operation.

   Remaining stale workspaces can be fixed manually with `jj workspace update-stale` run from that
   workspace's directory.

### Delete files (close only)

`ji close --delete-files` and the TUI's `k` toggle request recursive removal of the source directory
after close. The [deletion checks](cli.md#deleting-files) run before the close and just before ji
removes the files. The TUI also asks for confirmation between the two checks. Avoid creating or
restoring a workspace there during close. The final check can miss one that is still being created
or registers after the check.

The CLI reports a failed removal and exits non-zero after trying to move the shell out of the closed
workspace. The TUI shows the error. `Z` cannot bring back deleted files.

### Author override

When `ji-author` is set in `.config/ji.toml`, ji rewrites the author of the revisions it creates
with `jj metaedit --author`, keeping them out of `jj log --revision 'mine()'`. See
[`ji-author` in configuration.md](configuration.md#ji-author--string-optional).

Its reach is narrower than "every new revision": it covers the step-forward, fast-forward, and merge
revisions. It does **not** cover the working-copy commit `jj workspace add` creates, the squash
destination (an existing revision of yours being rewritten), rebased revisions, split results, or a
revision reached with `jj edit`.

## Failure boundaries

None of these operations is atomic. Each runs several jj commands, and a failure part-way leaves the
earlier ones done — with one exception, `ji new`, which unwinds what it can and reports the rest
(see the row for it below). The boundary that matters is the point after which the source workspace
is gone or the graph has already changed.

A conflicted or [ambiguous singular bookmark](troubleshooting.md#two-bookmarks-match-one-workspace),
a forced squash without revisions to squash, or a destination that fails to name one visible commit
stops the operation during planning.
A close can describe an empty merge even if `jj workspace forget` then fails.

| Method                        | If a later step fails                                                                                                                                                                                                                                                                                                                  |
| ----------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `close --method merge`        | Source already forgotten; the merge may not exist                                                                                                                                                                                                                                                                                      |
| `close --method squash`       | Source already forgotten; the squash may have run without the merge                                                                                                                                                                                                                                                                    |
| `close --method fast-forward` | Source already forgotten; the target may not have moved                                                                                                                                                                                                                                                                                |
| `close --method detach`       | Source already forgotten; bookmark placement and trivial-head cleanup may be incomplete                                                                                                                                                                                                                                                |
| `close --method abandon`      | The source is already forgotten, and ji may have abandoned some revisions. If the selection exceeds 50 revisions, ji stops before forgetting the source and discards nothing.                                                                                                                                                          |
| `transfer` (all methods)      | Revisions may already be created or rewritten before the step-forward, bookmark, or staleness steps run                                                                                                                                                                                                                                |
| `ji sync`                     | The same — the merge or fast-forward lands before bookmarks and `update-stale`                                                                                                                                                                                                                                                         |
| `ji new`                      | ji tries to delete the bookmark, forget the workspace, remove the directory, and restore the source. It keeps the directory if it detects changes or cannot verify it. See [creating a workspace](concepts.md#creating-a-workspace) and [troubleshooting.md](troubleshooting.md#a-ji-new-failed-part-way-through) for what can remain. |

For a close, follow the hint for
[recovery after forgetting the source](troubleshooting.md#close-stopped-after-forgetting-the-workspace).
If a sync or transfer stops because a workspace moved, run it again. It then starts from where the
workspaces are now. A squash that had already run stays.
Other failures of a sync or transfer usually print the restore point.

```text
{step} failed (jj op restore <op> undoes this command and later changes, including saved file edits)
```

`<op>` is the 12-hex-digit short ID of the operation current immediately before the command's
first mutation, after its protection snapshots.
Restoring it also reverts later changes jj recorded for other processes, including saved file edits.
If the operation log had diverged, the hint is `(see jj op log to recover)` instead.
ji does not suggest `jj undo`, which jj 0.48 refuses for an operation from another workspace.
Restoring affects jj state only: a deleted workspace directory, generated files,
and completed hook side effects are outside it.
