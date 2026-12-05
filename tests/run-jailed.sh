#!/bin/sh
# Run the test suite inside a disposable config jail, then prove the jail is
# clean.
#
# `TestEnv` gives each fixture an exact environment, but that only protects
# code which uses it. This is the outer layer: secure-config containment plus
# an allocation sentinel for subprocesses that bypass TestEnv. It is not an
# exact environment: it redirects the file-backed config roots but cannot
# remove ambient JJ_EDITOR, JJ_PAGER, JI_*, and so on. That is acceptable
# because the inner recipe is exact.
#
# Containment without detection would hide a leak, so the jail is inspected
# after every run.
#
# Used by `task test`, by scripts/publish/publish.fish for the staged snapshot,
# and as the standalone acceptance procedure. One implementation, because the
# failure modes below are easy to reintroduce one surface at a time.
#
# Usage: tests/run-jailed.sh [cargo-test-args...]
#   e.g. tests/run-jailed.sh --manifest-path /tmp/staged/Cargo.toml

set -eu

jail=$(mktemp -d "${TMPDIR:-/tmp}/ji-test-jail.XXXXXX")
# shellcheck disable=SC2329  # invoked indirectly, by `trap cleanup 0` below
cleanup() { rm -rf -- "$jail"; }
# POSIX spells EXIT as signal 0. The signal traps must terminate: a handler that
# merely cleans up and returns resumes the script, so a signal arriving after
# the test run but before the final exit would be swallowed and reported as
# success.
trap cleanup 0
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -p "$jail/home/.config" "$jail/config"

# CARGO_HOME/RUSTUP_HOME are commonly unset and derived from $HOME by rustup, so
# replacing HOME would break cargo before the suite even starts. These expand in
# this shell, where $HOME is still the real one; the assignments below do not
# take effect until `env` runs. This preserves their effective values across the
# substitution; it does not reconfigure them.
cargo_home=${CARGO_HOME:-$HOME/.cargo}
rustup_home=${RUSTUP_HOME:-$HOME/.rustup}

# `if/else`, never `if !`: `if ! cargo …; then status=1; fi` flattens a
# signal-derived 130/143 into 1, and `cargo …; status=$?` never assigns at all
# under `set -e` because the run dies before the capture.
# CARGO_TARGET_DIR needs no explicit passthrough: `env VAR=val cmd` augments the
# environment rather than replacing it (that would be `env -i`), so an exported
# CARGO_TARGET_DIR, which is how publish.fish supplies its staged target dir,
# is inherited unchanged. Naming it here would only add a word-splitting hazard.
if env \
    CARGO_HOME="$cargo_home" \
    RUSTUP_HOME="$rustup_home" \
    HOME="$jail/home" \
    XDG_CONFIG_HOME="$jail/home/.config" \
    JJ_CONFIG="$jail/config" \
    GIT_CONFIG_SYSTEM=/dev/null \
    GIT_CONFIG_GLOBAL=/dev/null \
    cargo test --workspace --locked "$@"; then
    test_status=0
else
    test_status=$?
fi

# The bar is absence, not emptiness: an empty repos/ can be residue from an
# allocation whose entry was later removed, and nothing here removes entries.
# `-e` follows symlinks and is false for a dangling one, so `-L` is needed too.
leak_status=0
for d in "$jail/home/.config/jj/repos" "$jail/home/.config/jj/workspaces"; do
    if [ -e "$d" ] || [ -L "$d" ]; then
        echo "LEAK: $d exists — a subprocess bypassed TestEnv and allocated in the jj config store" >&2
        ls -Ala "$d" >&2 2> /dev/null || true
        leak_status=1
    fi
done

# A signal-derived status outranks an ordinary leak failure.
[ "$test_status" -ne 0 ] && exit "$test_status"
exit "$leak_status"
