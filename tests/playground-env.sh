# shellcheck shell=bash
# Shared jail for the playground scripts. Source it, then call `playground_jail`
# before the first `jj` invocation.
#
# These are tests, not demonstrations of ambient behavior. Run against the
# developer's real environment, they would inherit jj aliases, revset aliases,
# `immutable_heads()`, templates and `git.colocate`, and `playground_paths.sh`
# would write into the real `$HOME`. `jj config set --repo` is avoided because
# it allocates an entry in `$XDG_CONFIG_HOME/jj/repos/` that outlives the
# repository these scripts throw away (jj 0.48.0,
# `config/src/secure_config.rs:163-198,405-419`).
#
# Identity comes from `JJ_USER`/`JJ_EMAIL`, jj's `EnvOverrides` layer, applied
# when a commit is created. `jj config set --repo user.*` could not do this
# anyway: `jj git init` creates the working-copy commit before config lines run.
#
# Set `JI_PLAYGROUND_AMBIENT=1` to opt out and use the real environment, for the
# rare case where you are deliberately reproducing something machine-specific.

playground_jail() {
    if [ "${JI_PLAYGROUND_AMBIENT:-0}" = "1" ]; then
        echo "(playground) JI_PLAYGROUND_AMBIENT=1 — using the real environment;" \
            "jj will read your config and may write to your config store" >&2
        return 0
    fi

    PLAYGROUND_JAIL="$(mktemp -d "${TMPDIR:-/tmp}/ji-playground.XXXXXX")"
    mkdir -p "$PLAYGROUND_JAIL/home/.config" "$PLAYGROUND_JAIL/config"

    # XDG_CONFIG_HOME is the only lever on jj's secure-config root; JJ_CONFIG
    # moves the user layer (and suppresses /etc/jj) but not the store.
    export HOME="$PLAYGROUND_JAIL/home"
    export XDG_CONFIG_HOME="$PLAYGROUND_JAIL/home/.config"
    export JJ_CONFIG="$PLAYGROUND_JAIL/config"

    export JJ_USER="Test"
    export JJ_EMAIL="test@test.com"
    export JJ_OP_HOSTNAME="host.example.com"
    export JJ_OP_USERNAME="test-username"

    export GIT_CONFIG_SYSTEM=/dev/null
    export GIT_CONFIG_GLOBAL=/dev/null
    export GIT_CONFIG_COUNT=1
    export GIT_CONFIG_KEY_0=init.defaultBranch
    export GIT_CONFIG_VALUE_0=master

    # Step out of any real repository before the first jj call.
    #
    # jj resolves a repository from the working directory on *every* invocation.
    # These scripts are usually run from a checkout of this project, which is
    # itself a jj workspace, so a jj command here would resolve the real repo
    # while carrying the jail's XDG_CONFIG_HOME, find that repo's `config-id`,
    # find no matching metadata in the jail, and "repair" it by allocating a
    # fresh entry, even for what looks like a pure read. Every path used below
    # is absolute, so the working directory is free to move.
    cd "$PLAYGROUND_JAIL" || return 1
}

# Remove the jail. Safe to call when `playground_jail` was skipped.
#
# Only for scripts that finish on their own. A script that hands a repository
# back for manual use must not call this: the repo was built under the jail's
# `XDG_CONFIG_HOME`, so removing it would leave every later command running
# ambient, against the developer's real config store.
playground_jail_cleanup() {
    [ -n "${PLAYGROUND_JAIL:-}" ] && rm -rf -- "$PLAYGROUND_JAIL"
    return 0
}

# Print the line a user must run to enter a handed-off playground, so their
# manual commands stay inside the same jail the fixture was built in.
playground_jail_handoff_hint() {
    [ -n "${PLAYGROUND_JAIL:-}" ] || return 0
    echo ""
    echo "  This playground is isolated. To keep your own commands inside it:"
    echo ""
    echo "    export HOME='$HOME' XDG_CONFIG_HOME='$XDG_CONFIG_HOME' JJ_CONFIG='$JJ_CONFIG'"
    echo ""
    echo "  Without that, jj falls back to your real config and will allocate an"
    echo "  entry in ~/.config/jj/repos/ for this throwaway repo."
    echo "  Delete the jail when done:  rm -rf '$PLAYGROUND_JAIL'"
}
