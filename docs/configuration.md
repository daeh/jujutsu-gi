# Configuration

ji reads per-project configuration from `.config/ji.toml` at the repository root. The file is meant
to be checked into version control, so everyone working on the repository shares the same workspace
paths, hooks, and templates.

> **Hooks are executable code, and the file is checked in.** `[pre-start]` and `[post-start]`
> commands run through `sh -c`, so `ji new` in a repository you did not write would run that
> repository's shell commands — including anything it cares to do with `jj git`. ji therefore asks
> first: see [hook approvals](#hook-approvals). Approval is a gate, not a review — read an
> unfamiliar `.config/ji.toml` before you approve it.

## Generating

```console
ji init                # generate .config/ji.toml
ji config init         # same
```

The generated file is the annotated template at [`src/ji.template.toml`](../src/ji.template.toml)
with every field commented out. Uncomment and fill in what you need.

`ji init` refuses to overwrite an existing file.

## Fields

### `repo` — string, optional

Overrides the `{{ repo }}` template variable. If unset or empty, ji uses the repository directory
name (the last path component of the repo root).

```toml
repo = "myproject"
```

### `workspace-path` — string

Template for the directory where `ji new` creates a new workspace. Default:

```toml
workspace-path = "../{{ repo }}.{{ bookmark }}"
```

The path is resolved relative to the repository root and expanded with template variables (see
below). Forward slashes in the `{{ bookmark }}` value are replaced with hyphens before substitution.
With the default template, a workspace for bookmark `feature/login` in repo `myproject` lands at
`../myproject.feature-login`, next to the `default` workspace's working copy.

`ji new --path` overrides this template. A relative `--path` resolves against the repository root,
the same as this template and as the TUI Create dialog's path field. Absolute paths are used as
given.

[`ji new --nested`](cli.md#nested-workspaces) uses only the last component of the expanded template.
If that component lacks `{{ bookmark }}`, ji uses the bookmark name with slashes replaced by
hyphens. In that case ji cannot derive the bookmark from the workspace name to
[manage it automatically](concepts.md#bookmarks).

### `log-template` — string, optional

A [jj template](https://docs.jj-vcs.dev/latest/templates/) passed to `jj log --template` for the
TUI's graph pane. If unset, ji uses the default jj template.

Guidelines:

- Every revision in the graph pane must render to the same number of lines. ji uses a fixed line
  count per revision to line up its own inline annotations (short change IDs, workspace markers)
  against the rendered graph.
- Put a constant number of `\n` characters at the top level of the template. Avoid `if(...)` blocks
  that emit conditional newlines — those change the per-revision line count and misalign the
  annotations.

Example:

```toml
log-template = '''
concat(
  separate(" ",
    change_id.shortest(),
    if(bookmarks, label("rest", "[ " ++ bookmarks ++ " ]"), ""),
    if(empty, label("empty", "(empty)"), ""),
    if(conflict, label("conflict", "CONFLICT"), "")
  ),
  " > ",
  if(description == "", label("description placeholder", "(no desc)"), description.first_line()),
  "\n"
)
'''
```

### `ji-author` — string, optional

Overrides the author on the revisions ji creates, via `jj metaedit --author` after each is made.
Format: `"Name <email>"`.

```toml
ji-author = "Jujutsu Gi <ji@null.com>"
```

This keeps ji's helper revisions out of your own authored history, so `jj log --revision 'mine()'`
stays focused on your work.

Its reach is narrower than "every revision ji creates". It covers:

- `(ji::step-forward)` revisions — the empty revisions ji inserts so a workspace is not left sitting
  on another's tip
- `(ji::fast-forward)` revisions
- `(ji::merge)` revisions

It does **not** cover the working-copy commit `jj workspace add` creates for a new workspace, the
squash destination (an existing revision of yours that jj rewrites), rebased revisions, split
results, or a revision reached with `jj edit`. See
[concepts.md](concepts.md#helper-revisions-and-jis-descriptions).

### `preserve-finder-xattrs` — bool, default `true`

jj stores only file content and mode; whenever it writes files into a working copy it strips macOS
Finder metadata (`com.apple.FinderInfo`, `com.apple.ResourceFork`), which breaks Finder aliases. ji
restores that metadata after its workspace operations. Set to `false` to disable the restore writes
— the fidelity warnings are still reported.

```toml
preserve-finder-xattrs = false
```

See [xattrs.md](xattrs.md) for the mechanism, restore rules, and limitations.

## Hooks

Two hook tables, both keyed by hook name and mapping to a shell command. Commands are run via
`sh -c` with the new workspace directory as cwd.
In a colocated workspace, hooks see a `.git` file (gitlink) for that workspace's Git worktree.

### `[pre-start]` — blocking, sequential, fail-fast

Runs after workspace creation, before `ji` returns (CLI) or before the TUI switches focus to the new
workspace. Hooks run in key order (BTreeMap — alphabetical). A non-zero exit aborts subsequent
hooks.

If a hook fails, the CLI tries to undo workspace creation and exits non-zero.
If ji detects changes in the destination directory or cannot determine whether it changed,
it keeps the directory.
The workspace may also [remain registered](troubleshooting.md#a-ji-new-failed-part-way-through).
The TUI always keeps the workspace, reports the failure as a status warning,
and continues to `[post-start]`.
Changes that any hook made outside the workspace directory remain in place.
See [how ji detects changes](concepts.md#creating-a-workspace)
and [what can remain after a failure](troubleshooting.md#a-ji-new-failed-part-way-through).

```toml
[pre-start]
deps = "uv sync"
mcp = """
if [ -f .mcp.json ]; then
  sed -i '' "s|$JI_DEFAULT_WORKSPACE_PATH|$JI_WORKSPACE_PATH|g" .mcp.json
fi
"""
```

Use for: dependency installation, file rewrites, anything the workspace needs before you start
working.

### `[post-start]` — fire-and-forget, background

Spawned in the background after `pre-start` completes. ji does not wait for them and does not
collect their exit codes. It does report a hook that fails to **start** — a warning on both
surfaces, with the exit status unchanged and nothing unwound — and goes on to start the remaining
entries. Once a hook is running, whether it succeeds is not something ji observes.

```toml
[post-start]
server = "npm run dev"
```

Use for: dev servers, watchers, long-running processes.

Because post-start hooks are not tracked, a background process started this way will keep running
after you close the workspace — ji has no handle to stop it. If you need lifecycle-managed
processes, run them under a supervisor (`launchd`, `tmux`, a project runner). See
[troubleshooting.md](troubleshooting.md#background-hooks-outlive-a-closed-workspace).

## Hook approvals

A hook command runs only after you have seen its exact text and approved it for that repository.
The first `ji new` in a repository with configured hooks shows them and asks; declining cancels the
command, because ji has no mode that creates a workspace while skipping its hooks.

**The key is the exact, unexpanded template.** Change a hook by one character and ji asks again —
which is the point: what you approved and what would run are the same string. Storing the
unexpanded text also means an approval covers every workspace you create from that repository,
rather than re-prompting because a path changed.

**Approval is per repository, keyed by its canonical path.** Two clones of the same project are two
repositories here, and each is asked once. ji uses the repository path alone to look up approvals.
It does not consult Git remotes for this check.

**Where it is stored.** `${XDG_CONFIG_HOME:-~/.config}/ji/approvals.toml`, outside the repository —
it is machine-local trust, not project configuration, and it is deliberately not something a
checked-in file can grant itself. Set `JI_APPROVALS_PATH` to point ji at another file. A directory
ji creates is `0700` and the file is `0600`.

A second file, `approvals.lock`, sits beside the store. It carries no data.
It exists so concurrent updates serialize on a path that stays put:
saving replaces `approvals.toml` itself, and a lock held on the replaced file would guard an inode
nobody reads any more.
It is created once and not removed afterwards, so you will see it even when nothing is running.
ji waits up to ten seconds for it and then reports rather than hanging;
if that happens with no other ji running, the file is safe to delete.

```console
ji config approvals list                      # every repository and its approved commands
ji config approvals add --configured          # approve this repository's configured hooks
ji config approvals add --configured --yes    # the same, without prompting (automation)
ji config approvals remove <IDENTITY>         # withdraw one repository's approvals
```

`add` takes no template argument: hook templates are multiline and shell-sensitive, and one retyped
at a shell prompt is not the one that would run. `list` and `remove` operate on the global store and
need no repository; `add --configured` reads the repository's configuration, so it needs one.
Templates are printed with control characters escaped, since they come from a file ji did not write.

**When it refuses.** With no terminal to ask on and an unapproved hook, `ji new` fails and says how
to approve. So does a store ji cannot vouch for: malformed, unreadable, owned by another user, not
owner-only, or in a directory that group or world can write. A directory that is merely readable —
`0755`, which is what an ordinary `~/.config/ji` looks like — is fine; what is refused is one
another local user could replace the file in.

ji rechecks approvals after acquiring the [repository lock](cli.md#taking-turns-in-one-repository).
It detects approvals withdrawn while you were reading the prompt,
but a withdrawal after that check can still go unnoticed.
Review each command before approving it.

Two smaller behaviors worth knowing. If the approval cannot be saved, the run you just confirmed
still goes ahead and ji warns; nothing is remembered, so the next run asks again. And a command
configured under two names is one question but two runs — deduplication decides how often you are
asked, never what executes.

## File templates

```toml
[templates]
".mcp.json" = """
{
  "mcpServers": {
    "myserver": {
      "command": "node",
      "args": ["{{ workspace_path }}/server.js"]
    }
  }
}
"""
```

Each entry writes a file in the new workspace. Keys are relative paths from the workspace root;
parent directories are created automatically. Values are expanded with the template variables below.

Two things to know before you rely on this:

> **Existing files are skipped, not overwritten.** If the destination already exists, ji leaves it
> alone and reports `template skipped <path> (already exists)`. Editing a generated file and then
> re-creating the workspace at the same path keeps your edits. One consequence: if a template key
> names a file that is *tracked in the repository*, `jj workspace add` materializes it first, so
> that template is always skipped.
>
> **Keys must stay inside the workspace.** An absolute key or one containing `..` is refused, and
> flagged at config-load time; a key that resolves outside the workspace through a symlinked parent
> is refused when the write is attempted. Since `.config/ji.toml` is checked in, that matters for
> repositories you did not write.

Writes happen in sequence, so a failure part-way can leave some files written and others not — on
the TUI, which keeps the workspace and reports. On the CLI a template failure unwinds the creation,
and the partial writes go with the directory.

## Template variables

| Variable                       | `workspace-path` | hooks & file templates | Description                                                   |
| ------------------------------ | ---------------- | ---------------------- | ------------------------------------------------------------- |
| `{{ home }}`                   | ✓                | ✓                      | `$HOME`                                                       |
| `{{ repo }}`                   | ✓                | ✓                      | Repository name — from `repo` field, else directory name      |
| `{{ bookmark }}`               | ✓                | ✓                      | Bookmark name for the new workspace, with `/` replaced by `-` |
| `{{ default_workspace_path }}` | ✓                | ✓                      | Absolute path to the `default` workspace                      |
| `{{ workspace_path }}`         |                  | ✓                      | Absolute path to the new workspace                            |
| `{{ workspace_name }}`         |                  | ✓                      | Directory name of the new workspace                           |
| `{{ change_id }}`              |                  | ✓                      | jj change ID of the new workspace's `@` at hook time          |

Variables marked only under "hooks & file templates" are not available in `workspace-path` because
the workspace does not yet exist when that template is resolved.

Hook commands can use either form. Every variable above is also exported to the hook process as
`JI_` plus its uppercased name — `JI_WORKSPACE_PATH`, `JI_BOOKMARK`, `JI_CHANGE_ID`, and so on:

```toml
[pre-start]
# Substituted at expansion time, and shell-quoted.
touch_marker = "echo {{ change_id }} > .ji/created-at"

# Read from the environment at run time. Quote it, as you would any variable.
same_thing = 'echo "$JI_CHANGE_ID" > .ji/created-at'
```

**Use hook placeholders outside shell quotes.** Each substituted value reaches `sh` as one argument,
even when it contains spaces or shell metacharacters.
You can attach literal text, as in `--dir={{ workspace_path }}`.
Adding your own quotes around a placeholder can expose part of the value as shell code.
Inside double quotes, use `$JI_*` instead, as in the `[pre-start]` example above.

A NUL byte in the command or any exported `JI_*` value prevents the hook from starting.
This stops the remaining `[pre-start]` hooks.
For `[post-start]`, ji reports the failure and tries the next hook.

**The guarantee covers the shell ji invokes.** A hook that hands the word to something which parses
it again — `eval`, a nested `sh -c`, an arithmetic context — is outside it; `$JI_*` is the safe form
there, expanded in a quoted position at that final depth.

**File templates and `workspace-path` are substituted verbatim**, with no quoting: they are file
contents and filesystem paths, not command lines.

**A substituted value is never rescanned.** Expansion walks the template once, left to right, so a
value that itself contains `{{ … }}`-looking text is inserted as-is rather than expanded a second
time. Only an exact `{{ name }}` naming a variable from the table above is replaced; unknown,
unclosed and differently-spaced placeholders are left as written.

## Template validation

ji validates the config at load time and produces five kinds of warning. Two apply anywhere a
template string appears:

- **Unknown variable** — a well-formed `{{ foo }}` where `foo` is not in the table above
- **Malformed delimiters** — something that looks like a variable but is not written as
  `{{ name }}`: `{{foo}}`, `{{ foo}}`, `{ foo }`

Two more apply only to `workspace-path`:

- **Missing bookmark** — the template has no `{{ bookmark }}`, so every workspace would resolve to
  the same path
- **Shell syntax** — the template contains `~` or `${…}`, which will not be expanded: paths are
  passed as process arguments, never through a shell

And one applies to `[templates]` keys, which are paths rather than templates:

- **Escaping template key** — the key is absolute or contains `..`, so it would write outside the
  workspace. The write itself refuses these too; the warning is so an `ji init`-generated config is
  flagged before anyone runs `ji new`

A `{{` with no closing `}}` is reported as a malformed delimiter — nothing is substituted for it, so
the literal text would otherwise reach the file or command unnoticed.

Behavior on warnings:

- **TUI** — a `ConfigWarning` modal appears before any workspace create action, listing them. You
  can proceed or cancel.
- **CLI** — warnings are printed to stderr and the command proceeds.

Fix a warning by correcting the template or removing the offending variable.

## Full example

```toml
# Override the default repo name (optional; defaults to directory name).
repo = "myproject"

# Put new workspaces next to the default workspace, named by bookmark.
workspace-path = "../{{ repo }}.{{ bookmark }}"

# Author override for ji-generated helper revisions.
ji-author = "Jujutsu Gi <ji@null.com>"

# Custom graph template for the TUI.
log-template = '''
concat(
  separate(" ",
    change_id.shortest(),
    if(bookmarks, label("rest", "[ " ++ bookmarks ++ " ]"), ""),
    if(empty, label("empty", "(empty)"), ""),
    if(conflict, label("conflict", "CONFLICT"), "")
  ),
  " > ",
  if(description == "", label("description placeholder", "(no desc)"), description.first_line()),
  "\n"
)
'''

# Blocking setup hooks.
[pre-start]
deps = "uv sync"
mcp = """
if [ -f .mcp.json ]; then
  sed -i '' "s|$JI_DEFAULT_WORKSPACE_PATH|$JI_WORKSPACE_PATH|g" .mcp.json
fi
"""

# Background services.
[post-start]
server = "npm run dev"

# Files generated per workspace.
[templates]
".mcp.json" = """
{
  "mcpServers": {
    "myserver": {
      "command": "node",
      "args": ["{{ workspace_path }}/server.js"]
    }
  }
}
"""
```
