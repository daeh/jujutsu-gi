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
  forget the source workspace; `abandon` additionally abandons its revisions.

## Reading the command sequences

In the diagrams, `src_eff` / `tgt_eff` are the effective heads, `src_at` / `tgt_at` are the actual
`@`, `lca` is the selected fork point, and `{src}` / `{tgt}` are the workspace names.
`[{ws}] jj ...` means the command runs with that workspace's directory as its working directory.

**The command sequences are condensed, not transcripts.** They show the shape of each method, and
several lines stand for more than one call — the single `jj abandon -- {src_trivial} {tgt_trivial}`,
for instance, represents a loop that re-checks each revision and abandons them one at a time,
stopping at the first revision a bookmark points to. They also omit `--ignore-working-copy` (see
below) and the protection and cleanup passes. Do not expect to paste them.

One of them is also **inaccurate in a specific way**, noted where it appears: the abandon comment in
[Close: abandon](#close-abandon). It is reproduced unchanged here on purpose; the correction sits in
the prose beside it.

### A note on `--ignore-working-copy`

Most `jj` commands ji runs as part of these operations — `jj squash`, `jj rebase`, `jj abandon`,
`jj bookmark set`, `jj workspace forget`, `jj log` reads — pass `--ignore-working-copy`, so jj
neither snapshots the working copy nor writes it out on each call. The deliberate exceptions are:

- **Explicit `jj util snapshot` calls** that capture pending edits at defined points: the entry/gate
  snapshot of the involved workspaces, the
  [pre-execution protection snapshot](#pre-execution-protection-snapshot) of attached workspaces,
  the snapshot before `jj workspace forget`, and the target snapshot ahead of the transfer merge
  variants. Close's merge is not in this list: it relies on the live `jj new` below to snapshot the
  target instead. Nor is the forget in `ji new`'s unwind, which deliberately does *not* snapshot:
  it is undoing a materialization, and capturing the on-disk state into a revision is the opposite
  of the intent. Close's forget does snapshot, because there the working copy holds work that is
  about to be integrated.
- **Commands that must read or write the working copy live** (auto-snapshot inherent): the
  merge-commit creation in the source/target workspace, `jj workspace add`,
  `jj workspace update-stale`, and the live `jj status`/`jj log` staleness and safety probes.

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

ji snapshots the attached workspaces to capture pending edits before a rebase:
third parties first and the involved source/target last,
with descendant-first ordering within each group.
A jj-stale third-party workspace is skipped separately;
its edits belong to the `jj workspace update-stale` workflow.
All other snapshot failures abort the operation.
Afterwards ji re-verifies that nothing but snapshots moved the operation log
and that the re-detected plan is equivalent to the validated one;
otherwise it aborts before the planned mutation.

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

The sync state records the repository's operation head at detection time, and ji re-checks it
immediately before executing. If the operation head has not moved, the cached information is used
as-is. If it has moved, what happens depends on the command:

- **Close and transfer abort** on any movement, with `repo changed externally, please retry`. Their
  executable plan spans revisions, bookmarks, and target entries beyond the recorded sync state, so
  there is no way to prove the plan is still the same one. In normal use this does not trigger — the
  TUI gate or CLI entry snapshot ran moments earlier.

- **Sync re-detects.** It recomputes the sync state, re-reads the operation head afterwards and
  retries once if the repository moved during detection, and proceeds only if the whole recomputed
  plan is equivalent to the validated one. Otherwise it aborts with the same message.

  Equivalence is not only about revisions. Whatever moved the operation head could have moved a
  bookmark instead, leaving every head and fork point identical — so sync also re-proves the
  bookmark plan's inputs before forgiving the movement: each workspace's singular bookmark must
  still resolve to the same bookmark, and each planned destination must still name exactly one
  visible commit. Any doubt aborts rather than placing a bookmark the preview did not describe.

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

One forced combination is refused rather than run: a squash needs revisions to squash, and in
`InSync` or `TargetOnly` the source has none of its own. Both squash methods stop there while
planning, before anything is mutated. Every other forced combination runs.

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

The result is linear only if the source's own revisions are — `--source roots(...)` carries
descendants and preserves whatever shape they had, so a fork in the source's history survives the
rebase as a fork.

**Available in:** `SourceOnly` or `Diverged`. `InSync` and `TargetOnly` have nothing on the source
side to rebase. Never chosen by adaptive; ask for it explicitly.

**Commands:**

```console
jj rebase --source "roots({lca}..{src_eff})" --onto {tgt_eff}
[{tgt}] jj new -m "(ji::step-forward)"   # skipped if tgt@ is already a trivial head
```

`jj rebase --source <revset>` rebases the given revisions *and their descendants*.
`roots({lca}..{src_eff})` selects the earliest revisions in that set — those with no ancestor also
in it — so rebasing them carries everything downstream onto `tgt_eff`.

That reach is worth knowing before you use this method: "their descendants" is not bounded by
`{lca}..{src_eff}`. It can include a revision serving as a third workspace's working-copy commit,
which the rebase will move and stale.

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

Squash the source's revisions into one, then merge that with the target's effective head, then step
both workspaces forward.

**Available in:** `SourceOnly` or `Diverged`. Never chosen by adaptive, and the TUI offers it only
when the source's revisions form a linear run. Forcing it in `InSync` or `TargetOnly` fails while
planning — the source has no revisions of its own — and nothing is mutated.

**Commands:**

```console
# X = latest(roots({lca}..{src_eff})) — one root of that set, chosen by committer timestamp.
jj squash --from "{lca}..{src_eff}" --into {X} --message "(ji::squash) ..."

[{src}] jj new -m "(ji::merge) {src}@{X} + {tgt}@{tgt_eff}" -- {X} {tgt_eff}
[{src}] jj new -m "(ji::step-forward)"
[{tgt}] jj new -m "(ji::step-forward)" -- {merge_id}
jj abandon -- {src_trivial} {tgt_trivial}    # only the trivials that existed pre-op
```

The squash destination is `X = latest(roots({lca}..{src_eff}))` — a **root of that set**, selected
by committer timestamp, not a position along a path. When the set has several incomparable roots,
`latest()` picks one of them.

`X` keeps its change ID and takes on the combined content, which is why the change ID survives the
operation. Every other revision in the range is emptied and abandoned by jj: `jj squash` removes the
`--into` destination from its source set, then drops each remaining source once it is empty. The
squash message is a structured multi-section string preserving each original revision's description
under `### (ji::squash) revision N of M ...` headers.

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

`ji close` integrates the source's work into the target and then forgets the source workspace.

The two disposal methods do not integrate anything, and they differ from each other more than their
shared label suggests: `abandon` discards the source's work, while `detach` keeps it — the revisions
stay in the graph, and only the workspace goes away. Do not read "disposal" as "discards your work".

**Close forgets the source workspace first, before it merges, squashes, or edits.** If a later step
fails, the workspace is already gone. See [failure boundaries](#failure-boundaries).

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

The `jj util snapshot` (run without `--ignore-working-copy`) captures any uncommitted edits in the
source workspace before it is forgotten, so you don't lose pending work. Every other `jj` call in
this sequence passes `--ignore-working-copy`.

**Diagram:**

```text
| INITIAL |  t@: A → B → C
|  STATE  |  s@: ↳ X → Y → Z

                   @
t@:  A → B → C  →  M
     ↳ X → Y → Z ↗
```

`M` has parents `tgt_eff` (`C`) and `src_eff` (`Z`). `tgt@` is exactly `M` — no step-forward commit
after. The source's chain (`X → Y → Z`) still lives in the graph; the `↗` from `Z` points up into
`M`, showing that `Z` is `M`'s second parent. The source workspace is forgotten but its revisions
remain.

### Close: squash

```console
ji close <target> --method squash
```

Forget the source, squash its revisions into one, then merge that with the target. The
target's `@` is the merge commit, and the source's singular bookmark lands on the revision the chain
was squashed into.

**Available in:** `SourceOnly` or `Diverged`. Never chosen by adaptive, and the TUI offers it only
when the source's revisions form a linear run. Forcing it in `InSync` or `TargetOnly` fails while
planning — the source has no revisions of its own — and nothing is mutated.

**Commands:**

```console
[{src}] jj util snapshot
jj workspace forget -- {src_name}
jj squash --from "{lca}..{src_eff}" --into {X} --message "(ji::squash) ..."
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
parents `X*` and `tgt_eff` (`C`); `tgt@` is exactly `M`. The `-----↗` traces from `X*` rightward and
up into `M`, indicating that `X*` is `M`'s second parent. The source workspace is forgotten.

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
commit without creating a new revision. The target's previous `@` (at `A`) is abandoned if it was a
trivial head. The source workspace is forgotten.

### Close: detach

```console
ji close --method detach
```

Forget the source workspace and keep its work. After applying the selected bookmark policy, ji
abandons the unreferenced trivial heads it skipped while resolving the effective head. A trivial
head still pinned by a retained non-singular bookmark stays in the graph.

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
jj abandon -- {unreferenced_trivial_heads...}                # if any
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

The meaningful source revisions (`X → Y → Z`) still live in the graph as an anonymous branch off
`A`. Use `detach` when you want to keep the work reachable but no longer want a workspace sitting on
it. Trivial heads are removed unless an explicitly retained non-singular bookmark still pins them.
The source workspace is forgotten, so the `s@` row shows only the surviving revisions — the `@`
marker below `Z` marks where the last `@` sat before the forget, not a live working-copy commit.

### Close: abandon

```console
ji close --method abandon
```

Forget the source workspace *and* abandon its revisions. This is the one method that throws work
away.

**Available in:** any sync state. No target is required — one you pass is resolved (an unknown name
errors) but unused.

**Commands:**

```console
[{src}] jj util snapshot
jj workspace forget -- {src_name}
jj abandon -- {rev1} {rev2} ... {revN}   # every revision in the source workspace's chain
```

The fence's comment says "every revision in the source workspace's chain". Two corrections. The set
is the workspace's **default-relative revision list** — `default@.."<ws>"@`, the same list the TUI
info panel shows — which is an ancestor set and need not be a chain. And the single `jj abandon`
line stands for a loop that re-checks each revision and abandons them one at a time, stopping at the
first one a bookmark points to.

ji caps the operation at 50 revisions (`MAX_DESTRUCTIVE_REVISIONS`). The cap is checked **before**
the workspace is forgotten, alongside the other pre-flight checks, so a workspace over the cap is
refused with nothing destroyed; see [failure boundaries](#failure-boundaries).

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

A workspace usually carries one or more bookmarks. ji splits them into two groups:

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

| Operation                                  | Source singular bookmark      | Target singular bookmark |
| ------------------------------------------ | ----------------------------- | ------------------------ |
| `ji sync` — source ahead                   | `S`                           | `S`                      |
| `ji sync` — target ahead                   | `T`                           | `T`                      |
| `ji sync` — diverged                       | the merge                     | the merge                |
| `ji sync` — already in sync                | not touched                   | not touched              |
| `ji transfer --method fast-forward-target` | `S`                           | `S`                      |
| `ji transfer --method fast-forward-source` | `T`                           | `T`                      |
| `ji transfer --method merge`               | the merge                     | the merge                |
| `ji transfer --method squash`              | the merge                     | the merge                |
| `ji transfer --method rebase`              | `S`                           | `T`                      |
| `ji close --method merge`                  | `S`                           | the merge                |
| `ji close --method squash`                 | **the surviving squash root** | the merge                |
| `ji close --method fast-forward`           | `S`                           | `S`                      |
| `ji close --method detach`                 | `S`, frozen before the forget | not touched              |
| `ji close --method abandon`                | **deleted**                   | not touched              |

Two rows deserve a word. **Squash-close** leaves the source's bookmark on the revision the chain was
squashed *into* — a squash preserves that revision's change ID, while the pre-squash effective head
is consumed and can no longer be placed on at all. **Detach** freezes its value at planning rather
than recomputing it before the forget; it is the same definition, read earlier.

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

`ji close --delete-files` (CLI) or the `k` toggle in the TUI close dialog removes the source
workspace directory *after* the jj-level close succeeds, using a recursive directory delete — the
TUI preview renders this as `remove directory <path>`, which is a description rather than a command:
no shell is involved and ji never runs `rm`. In the TUI it is gated behind
an extra confirmation prompt; in the CLI it runs unconditionally. If the deleted directory was your
current directory, ji writes a `cd <repo_root>` directive to the
[shell wrapper](shell-integration.md) so your shell leaves it.

A removal failure is printed and exits non-zero — after the `cd` rescue, so your shell is never
left in a directory that no longer exists. The deletion is not recorded in ji's undo history, so `Z`
cannot bring the directory back. The same holds for a hook approval: it lives in the global
approvals store rather than the operation log, so undo does not reach it either.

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

Failures that happen *before* that boundary leave nothing done. Bookmark planning is one: a
conflicted or ambiguous singular bookmark, a forced squash with no revisions to squash, and a
planned destination that does not name exactly one visible commit all stop the operation before its
first mutation.

| Method                        | If a later step fails                                                                                                                                                                                                                                                                                                                                         |
| ----------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `close --method merge`        | Source already forgotten; the merge may not exist                                                                                                                                                                                                                                                                                                             |
| `close --method squash`       | Source already forgotten; the squash may have run without the merge                                                                                                                                                                                                                                                                                           |
| `close --method fast-forward` | Source already forgotten; the target may not have moved                                                                                                                                                                                                                                                                                                       |
| `close --method detach`       | Source already forgotten; bookmark placement and trivial-head cleanup may be incomplete                                                                                                                                                                                                                                                                       |
| `close --method abandon`      | Source already forgotten; some revisions may already be abandoned. The 50-revision cap is checked *before* the forget, so an over-cap workspace is refused with nothing destroyed                                                                                                                                                                             |
| `transfer` (all methods)      | Revisions may already be created or rewritten before the step-forward, bookmark, or staleness steps run                                                                                                                                                                                                                                                       |
| `ji sync`                     | The same — the merge or fast-forward lands before bookmarks and `update-stale`                                                                                                                                                                                                                                                                                |
| `ji new`                      | Unwound as far as it can be: bookmark, registration, destination directory, and the source workspace's revision. Hook side effects, a destination a hook changed, and anything a failed unwind step names remain — see [creating a workspace](concepts.md#creating-a-workspace) and [troubleshooting.md](troubleshooting.md#a-ji-new-failed-part-way-through) |

When a mutating step fails part-way, its recovery hint reads:

```text
{step} failed (to return to before this command: jj op restore <op>)
```

`<op>` is the 12-hex-digit short ID of the operation current immediately before the command's
first mutation, after its protection snapshots.
If the operation log had diverged, the hint is `(see jj op log to recover)` instead.
ji does not suggest `jj undo`, which jj 0.48 refuses for an operation from another workspace.
Restoring affects jj state only: a deleted workspace directory, generated files,
and completed hook side effects are outside it.
