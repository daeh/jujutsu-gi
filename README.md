# ji: Jujutsu workspace manager

![ji](docs/assets/ji-create.jpg)

`ji` manages [Jujutsu (jj)](https://docs.jj-vcs.dev/latest/) workspaces.
A *workspace* is a working copy plus its associated repository, jj's equivalent of a git worktree.
One repository can back many workspaces, each with its own working-copy commit.

`ji` creates, switches, syncs, transfers between, and closes workspaces.
It includes:

- An interactive TUI workspace switcher with a `jj log` graph pane and one-key workspace operations
- A non-interactive CLI exposing the same workspace operations for scripts and agentic workflows
- Per-project configuration: workspace-path templates, pre/post-start hooks, and file templates
- Operations that adapt to the graph:
  `ji` compares the two workspaces' effective heads against their selected fork point,
  classifies the pair into one of four sync states, and picks a method:
  fast-forward when one side is behind, merge when both moved.
  `rebase` and `squash` are available as explicit methods
- Undo/redo of `ji` actions from the TUI:
  `ji` records the `jj` operation-log head before and after each action,
  and `Z` runs `jj op restore` back to it
- macOS file-metadata fidelity: jj writes fresh files into a working copy and strips their xattrs,
  so `ji` restores them and Finder aliases survive workspace operations.
  `ji` also reports hard links that jj broke

macOS 15 (Sequoia) or later only.

New to `ji`, or wondering what those empty `(ji::step-forward)` revisions in your log are?
[docs/concepts.md](docs/concepts.md) explains `ji`'s model in jj's own terms.

> [!NOTE]
> `ji` is a lightweight wrapper (a *gi*) for jujutsu.
> `ji` is a contraction of ***j***(j-g)***i***.

## A handrail for learning jj

Every `ji` operation comes down to a short sequence of jj commands.
The TUI close/transfer dialog sketches the commands it is about to run when space allows.
Press `c` to copy them to the clipboard, even when the preview is hidden.
If you are still building intuition for jj's primitives,
watching what fast-forward, merge, rebase, and squash look like against real repository state
is a useful way to get it.

The sketch is not a full transcript.
It shows the main graph, workspace, and bookmark commands,
and leaves out the protection snapshots, freshness checks, and cleanup passes.
The bookmark lines are exact: preview and execution read one plan,
so a `jj bookmark set` line names the revision the bookmark will land on.
[docs/tui.md](docs/tui.md#close-and-transfer) has the details.

![ji-merge](docs/assets/ji-transfer-detail.gif)

## Requirements

- macOS 15 (Sequoia) or later
- [jj](https://docs.jj-vcs.dev/latest/) v0.48.0 or later
- Git 2.42 or later (jj's minimum)

## Install

```console
brew tap daeh/jujutsu-gi
brew trust --formula daeh/jujutsu-gi/ji
brew install ji && ji config shell install
```

This builds `ji` from source (via Homebrew's `rust`) and installs `jj` as a dependency.
macOS only.
`brew trust` marks the formula as loadable, which Homebrew requires for non-official taps.
`ji config shell install` adds the wrapper
that lets `ji` change your shell's directory on switch (see below).
Verify in a new terminal:

```console
ji --version
```

<details>
<summary>Install without Homebrew</summary>

Build and install the release binary directly:

```console
cargo build --release && cp target/release/ji ~/.local/bin/ && codesign -f -s - ~/.local/bin/ji
```

Or install with cargo from the repository:

```console
cargo install --git https://github.com/daeh/jujutsu-gi ji
```

Make sure `~/.local/bin` (or `~/.cargo/bin`) is on your `PATH`.

</details>

## Shell integration

```console
ji config shell install
```

This installs a wrapper function for zsh, bash, or fish (detected from the shell you ran it in).
For zsh and bash it adds a sourcing line to your shell startup;
for fish it installs an autoloaded function (no startup-file edit).
The wrapper lets `ji` change the current shell's working directory when you switch workspaces.
It previews what it will change and prompts before writing (`--yes` skips the prompt).

See [`docs/shell-integration.md`](docs/shell-integration.md) for the files it touches,
the mechanism, and manual installation.

## First use

```console
cd /path/to/your/jj-repo/
ji init                    # generate .config/ji.toml
ji                         # launch the TUI
```

The TUI shows a workspace list on the left and a `jj log` graph on the right.
Press `Enter` to switch to a workspace, `n` to create a new one, `?` for the in-app help,
and `q` to quit.

## CLI

```console
ji                               # launch the TUI
ji switch <TARGET>               # switch to a workspace (by name, bookmark, or change ID prefix)
ji new <BOOKMARK>                # create a workspace and a bookmark of that name
ji close [TARGET]                # forget the source workspace, then integrate its work into the target
ji transfer [TARGET]             # move work between workspaces (both stay open)
ji sync [TARGET]                 # converge two workspaces
ji ls                            # list workspaces (alias: ji list)
ji init                          # generate .config/ji.toml
ji config shell install [SHELL]  # install shell integration
ji config shell init    [SHELL]  # print shell integration to stdout
```

Every command accepts `--help`.
Full flag reference and behavior: [`docs/cli.md`](docs/cli.md).

### Flag summaries

```console
ji new <BOOKMARK> [--revision <REVISION>] [--path <PATH>] [--message <MESSAGE>]
                  [--nested] [--create-if-necessary]

ji close [TARGET] [--source <SOURCE>] [--delete-files]
                  [--method {adaptive, merge, squash, fast-forward, detach, abandon}]

ji transfer [TARGET] [--source <SOURCE>]
                     [--method {adaptive, merge, fast-forward-target, fast-forward-source,
                                rebase, squash}]

ji sync [TARGET] [--source <SOURCE>]
```

[`ji new --nested`](docs/concepts.md#nested-workspaces) creates the workspace under
`.ji/workspaces/` in the current workspace and prints its path without switching directories.

`--revision` takes a jj revset that must resolve to a single revision;
it selects the parent of the new workspace's working-copy commit rather than being reused as it
(see [docs/concepts.md](docs/concepts.md#creating-a-workspace)).

`ji sync` has no `--method` flag.
It always picks the strategy that fits the sync state:
fast-forward if one side is behind, merge if both moved.

`ji close` needs a target for the non-disposal methods
(`adaptive`, `merge`, `squash`, `fast-forward`):
pass a positional `TARGET` with or without `--source`.
With `--source`, omitting `TARGET` selects the `default` workspace.
A bare `ji close` errors.
The disposal methods `detach` and `abandon` do not require a target.
A target you pass is still resolved, so an unknown name errors, but it is otherwise unused.

Operations, diagrams, and when to use each method: [`docs/operations.md`](docs/operations.md).

## TUI keybindings

| Key             | Action                                                     |
| --------------- | ---------------------------------------------------------- |
| `↑` `↓` `k` `j` | Navigate the workspace list (or graph, if focused)         |
| `→` `←`         | Step through the workspace's revision list                 |
| `Enter`         | Switch to the selected workspace                           |
| `Tab`           | Toggle focus between workspace list and graph pane         |
| `n`             | New workspace                                              |
| `x`             | Close workspace                                            |
| `s`             | Sync with another workspace                                |
| `t`             | Transfer changes between workspaces                        |
| `v`             | Pick a revision to split                                   |
| `b`             | Manage bookmarks                                           |
| `c`             | Copy workspace info to clipboard                           |
| `i`             | Toggle description / changed-files view                    |
| `r`             | Cycle sort mode (log order → alphabetical → last modified) |
| `u`             | Update a stale workspace                                   |
| `o`             | Open the jj operation log pane                             |
| `Z` / `Y`       | Undo / redo ji actions                                     |
| `?` / `/`       | Toggle the help pane                                       |
| `q`             | Quit                                                       |

Full TUI reference including dialog keybindings: [`docs/tui.md`](docs/tui.md).

## Configuration

A project's config lives at `.config/ji.toml` in the repository root
(the `default` workspace), following the [config-dir](https://github.com/pi0/config-dir) convention.
It should be tracked by version control.
Generate a starter config with `ji init`, then uncomment the sections you need.

Hooks run through `sh -c`, and `.config/ji.toml` is checked in, so ji asks before running one.
The first `ji new` in a repository shows each hook command's exact text
and stores your approval against that repository; editing a hook asks again.
Declining cancels the command.
Approve a batch ahead of time with `ji config approvals add --configured`,
and read an unfamiliar `.config/ji.toml` anyway.

```toml
# Where new workspaces are created (relative to the repo root).
workspace-path = "../{{ repo }}.{{ bookmark }}"

# Blocking setup hooks run after workspace creation, in key order.
[pre-start]
deps = "uv sync"

# Background hooks spawned after pre-start completes.
[post-start]
server = "npm run dev"

# Files generated per workspace.
[templates]
".envrc" = 'export PROJECT_ROOT="{{ workspace_path }}"'
```

Full field reference, template variables, and hook semantics:
[`docs/configuration.md`](docs/configuration.md).

## Documentation

| Page                                                   | What it covers                                                           |
| ------------------------------------------------------ | ------------------------------------------------------------------------ |
| [docs/concepts.md](docs/concepts.md)                   | ji's model in jj terms: effective heads, sync states, helper revisions   |
| [docs/installation.md](docs/installation.md)           | Prerequisites, build, install, upgrade                                   |
| [docs/shell-integration.md](docs/shell-integration.md) | The shell wrapper and how to install it                                  |
| [docs/configuration.md](docs/configuration.md)         | Full `.config/ji.toml` reference                                         |
| [docs/cli.md](docs/cli.md)                             | Every subcommand and flag                                                |
| [docs/tui.md](docs/tui.md)                             | TUI layout, keybindings, dialogs, modes                                  |
| [docs/operations.md](docs/operations.md)               | Sync, transfer, and close: diagrams and command sequences                |
| [docs/xattrs.md](docs/xattrs.md)                       | macOS Finder aliases, xattrs, and hard links across workspace operations |
| [docs/troubleshooting.md](docs/troubleshooting.md)     | Problem / solution pairs                                                 |

## License

MIT
