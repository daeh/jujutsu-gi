# macOS file metadata — Finder aliases, xattrs, hard links

jj (like git) stores only file content and a file mode (regular, executable, symlink). Anything else
a file carries on disk is not versioned:

- **Extended attributes (xattrs)** — including `com.apple.FinderInfo`, the attribute that makes a
  Finder alias an alias
- **Hard links** — two tracked paths sharing one inode

Whenever jj writes a file into a working copy — creating a workspace, merging, resolving staleness —
it writes a fresh one: xattrs are stripped and hard links become independent files. Symlinks are
unaffected, since jj tracks them as their own file mode.

## What that does to Finder aliases

A Finder alias is a regular file whose content is bookmark data and whose alias-ness lives in a
32-byte `com.apple.FinderInfo` xattr (`alisMACS` plus the kIsAlias flag). After jj rewrites the file
the bookmark data survives byte-for-byte, but the xattr is gone — macOS stops treating the file as
an alias and shows a plain document.

## What ji does

Before an operation that rewrites working-copy files, ji records the Finder-relevant xattrs
(`com.apple.FinderInfo`, `com.apple.ResourceFork`) and the hard-link identity of the tracked files.
How much it captures depends on the operation:

- `ji close`, `ji transfer`, `ji sync` — workspaces assessed as attached during the
  [protection snapshot](operations.md#pre-execution-protection-snapshot).
  Workspaces skipped as unattached or with an unavailable root are excluded.
- `ji new` — the **selected source** workspace only: the one the new workspace branches from, which
  on the CLI is the workspace containing your current directory and in the TUI is the workspace
  selected in the list. Afterwards ji restores metadata to the source and to the newly created
  workspace.
  ji also notes which of the source's files are bookmark data without the alias flag,
  so a warning can say when a flag was already gone.

For `ji new` that restore happens **before** template files are written and hooks run, so a hook
sees intact aliases rather than files ji is about to repair. It also happens on the paths where
creation does not finish: after a failed creation has been unwound (the unwind moves the source
workspace, and jj strips metadata whenever it materializes files) and when the TUI keeps a workspace
whose later phases failed. Warnings from those passes are reported with the failure.

After the operation it restores what it can and warns about what it cannot:

- **Identical content** — a rewritten file whose bytes match a recorded copy gets that copy's full
  Finder metadata back. This covers unchanged aliases, aliases carried into a new workspace, and a
  new alias merged from one workspace into another.
- **Retargeted alias** — bookmark data whose bytes changed still gets the alias flag back (the flag
  is content-independent). The old resource fork is not re-attached to new content.
- **Genuinely different content** — a plain file that replaced an alias gets nothing; ji never
  invents metadata.
- Files that still carry Finder metadata are left untouched — ji never overwrites metadata that
  survived or that you set yourself.

Only `com.apple.FinderInfo` and `com.apple.ResourceFork` are handled. System-managed attributes
(`com.apple.provenance`, `com.apple.quarantine`) are never copied.

ji reads resource forks with a growing buffer until a read returns fewer bytes than requested.
Only a buffered read can establish absence; size probes are not used.
Identical forks share one exactly sized allocation across paths and workspaces.
Capture retains at most 1 GiB of distinct fork bytes; duplicates cost no additional budget.
It warns when a fork exceeds 256 MiB, cannot be allocated, or exceeds the capture budget.
Skipping a fork still allows FinderInfo to be captured and restored.
Reads do not provide an atomic snapshot of a fork another process is changing.

### Warnings

ji reports these on CLI stderr, as `(ji)::warning:` lines (`(ji)::sync warning:` for `ji sync`),
and in the TUI status line.
When several files in one workspace get the same warning, ji reports them once:
a line with the count, such as `hard link broken: 2 files in <workspace> are now independent files`,
then one path per line.
The TUI shows a list of up to four paths whole, and the first three of a longer one with how many
more there are; `p` copies the whole list.

- `resource fork not captured: <workspace>:<path> (<reason>); lost if jj rewrote the file`
  — capture skipped the fork because it was over the per-fork size limit,
  buffer allocation failed, or it was over the capture's total budget.
- `hard link broken: <workspace>:<path> is now an independent file` — a hard-linked file was
  rewritten as an independent copy. Content is preserved; the shared inode is not. Re-link manually
  if needed (`ln -f <original> <copy>`).
- `finder alias: <workspace>:<path> has bookmark data but no restorable Finder metadata`
  `(alias flag lost)`
  — the file looks like an alias, but no on-disk copy exists to take metadata from (for example, the
  alias only exists in an old revision).
- `finder alias: <workspace>:<path> has bookmark data but no alias flag; the copy in <source> was`
  `already stripped, so there was none to restore (see docs/xattrs.md)`
  — the copy ji captured was bookmark data without the alias flag, so the flag was gone before this
  operation, for example after an earlier jj command rewrote that file.
  ji still restores whatever metadata the copy had, such as a label or a resource fork, and warns
  because Finder will not resolve the file as an alias.
  `ji new` checks every file in its source; the other operations can name only copies that still
  carried some Finder metadata.
  [Repairing an already-stripped alias](#repairing-an-already-stripped-alias) restores the flag.
- `stopped handling Finder metadata in <workspace> at <path>` and
  `did not restore Finder metadata in <workspace>` — the directory stopped being a workspace of this
  repository partway through, so ji declined to read from it or write into it.
  The [pre-execution protection snapshot](operations.md#pre-execution-protection-snapshot)
  skips a workspace in the same state.

### When it is an error rather than a warning

Workspace identity refusals are advisories about *other* workspaces: the operation is unaffected
and ji handled less than it would have.
The same state on a workspace the command acts on is not an advisory.
Those workspaces are a sync or transfer source or target, a close source, `ji new`'s source,
and the workspace `ji new` just created.

- Found before the operation starts, it stops the command. Nothing has been changed.
- Found after, it cannot stop anything, so it is reported as an operation error and the CLI
  exits non-zero. The operation itself stands; what failed is the metadata pass over a directory ji
  can no longer vouch for.

## Configuration

```toml
# .config/ji.toml
preserve-finder-xattrs = true # default
```

Setting it to `false` disables the restore writes; the fidelity warnings are still reported. See
[configuration.md](configuration.md#preserve-finder-xattrs--bool-default-true).

## Limitations

- Metadata exists only on disk, never in the repository. An alias present only in a revision that no
  current workspace has checked out cannot be restored — ji warns instead.
- ji restores only around its own operations. Anything else that causes jj to replace a tracked file
  — `jj workspace add`, `jj new`, `jj op restore`, `jj workspace update-stale`, or plain jj in
  another shell — strips the metadata with nothing to put it back. The trigger is jj rewriting the
  file, not the command you ran: a jj command that does not touch a given file leaves its metadata
  alone.
- If an error aborts a sync, close or transfer before its restore pass, no Finder metadata is
  restored and none of that pass's warnings are reported.
  Files jj had already rewritten keep their data but lose their metadata.
  When `ji new` fails and unwinds, it still runs its best-effort restore of the source afterwards.
- A conflicted alias (conflict markers in the data fork) matches no restore rule. Resolve the
  conflict; a later ji operation can then restore the flag.

## Repairing an already-stripped alias

The bookmark data survives, so re-adding the FinderInfo xattr fully restores an alias:

```console
xattr -wx com.apple.FinderInfo \
    "616C69734D414353800000000000000000000000000000000000000000000000" <file>
```

## Prefer symlinks where possible

Symlinks round-trip through jj perfectly. If you don't need alias semantics (an alias keeps tracking
a target that moves; a symlink does not), a symlink is the only link type jj can represent
faithfully.
