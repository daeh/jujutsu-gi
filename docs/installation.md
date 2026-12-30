# Installation

## Supported platform

macOS 15 (Sequoia) or later only. ji uses macOS-specific behavior (codesigning on install,
the macOS pasteboard for copying) and is not tested elsewhere.

## Prerequisites

- **[jj](https://docs.jj-vcs.dev/latest/) v0.48.0 or later** on `PATH`. Verify with `jj --version`.
- **Git 2.42 or later** (jj's minimum). Verify with `git --version`.
- **Rust 1.101 or later** (edition 2024). The repository's `rust-toolchain.toml` selects the stable
  channel with `clippy` and `rustfmt`; `rustup` installs it automatically on first build.
- **[Task](https://taskfile.dev)** (recommended). Every build and maintenance command in this
  project is a Task target.

Rust and Task are for a from-source build.
**Homebrew** (below) installs `ji` and its `jj` dependency for you.

jj reports its Git minimum when Git rejects a required option, rather than checking up front.
Creating a workspace in a colocated repository is where an older Git can prevent `ji new`.

## Install with Homebrew (recommended)

```console
brew tap daeh/jujutsu-gi
brew trust --formula daeh/jujutsu-gi/ji
brew install ji && ji config shell install
```

Homebrew builds `ji` from source (using its own `rust`) and installs `jj` as a runtime dependency.
`brew trust` marks the formula as loadable, which Homebrew requires for non-official taps.
`ji config shell install` adds the wrapper that lets `ji` change your shell's directory on switch
(see below). Verify:

```console
ji --version
```

To upgrade later: `brew update && brew upgrade ji`.

## Build and install

```console
task release
```

This builds a universal (Apple Silicon + Intel) release binary, generates the `ji(1)` man page and
shell completions, installs the binary to `~/.local/bin/ji` (codesigned with an ad-hoc signature)
and the man page to `~/.local/share/man/man1/`, and installs the shell integration for the active
shell (falling back to `$SHELL`). `~/.local/bin` must be on your `PATH`.
It first checks that jj is on `PATH` and at least the minimum version above, and stops if not.

Verify the install:

```console
ji --version
```

Manual alternative (without Task):

```console
cargo build --release
cp target/release/ji ~/.local/bin/
codesign -f -s - ~/.local/bin/ji
```

## Shell integration

`task release` already installs the wrapper for the active shell (falling back to `$SHELL`). If you
used the manual build above, or want integration for an additional shell, run:

```console
ji config shell install [SHELL]
```

With no argument it targets the active shell (falling back to `$SHELL`); pass `zsh`, `bash`, or
`fish` to install another, or `--all` to install for every shell that already has a config. The
wrapper lets `ji` change your shell's current directory when you switch workspaces. See
[shell-integration.md](shell-integration.md) for details and for manual installation.

## Upgrading

Pull the latest source and re-run `task release`. The build is incremental. To force a clean
rebuild, run `task release:clean` (equivalent to `task clean && task release`).

## Uninstall

Remove the shell integration first, then the binary.

If you installed with Homebrew:

```console
ji config shell uninstall   # only if you enabled it
brew uninstall ji
brew untap daeh/jujutsu-gi
```

If you built from source:

```console
task uninstall
```

That removes everything `task release` installed, in the order that works: shell integration first
(while the binary that knows how to remove it still exists), then the binary and the man page. It
uninstalls the integration for **every** supported shell rather than the currently active one —
`task release` installs for whichever shell was active at the time, so the two need not be the same.
If shell cleanup fails it stops and leaves the binary and man page in place, so you can resolve the
problem and re-run; running it twice is otherwise harmless.

By hand, if you prefer:

```console
ji config shell uninstall zsh
ji config shell uninstall bash
ji config shell uninstall fish
rm ~/.local/bin/ji
rm ~/.local/share/man/man1/ji.1
```

`task release` installs the man page as well as the binary, so removing only `~/.local/bin/ji`
leaves it behind.

`ji config shell uninstall` removes the wrapper files and the rc stanza that `install` added. Pass a
shell name to target one shell; otherwise it uses the active shell (falling back to `$SHELL`). See
[shell-integration.md](shell-integration.md).
