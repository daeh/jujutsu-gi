#!/usr/bin/env bash
# Scaffolds a jj repo with workspaces created through ji for manual TUI testing.
# Usage: task playground
set -euo pipefail
export JI_LOG=1

# Isolate jj before the first invocation: identity via JJ_USER/JJ_EMAIL, and a
# throwaway HOME/XDG_CONFIG_HOME/JJ_CONFIG so this script cannot write into the
# developer's real jj config store. See tests/playground-env.sh.
# shellcheck source=tests/playground-env.sh
. "$(dirname "$0")/playground-env.sh"
playground_jail

DIR="$(mktemp -d "${TMPDIR:-/tmp}/ji-interactive.XXXXXX")"
DIRECTIVE="$(mktemp "${TMPDIR:-/tmp}/ji-directive.XXXXXX")"
# The jail deliberately outlives this script: the repo below is handed back
# for manual use and was built under the jail's XDG_CONFIG_HOME.
trap 'rm -f "$DIRECTIVE"' EXIT

REPO="$DIR/repo/eg"
mkdir -p "$REPO"

# --- init repo ---
jj git init "$REPO"

# --- build some history on default ---
cd "$REPO"
echo "base" > base.txt
jj describe -m "initial commit"
jj new -m "second commit"
echo "second" > second.txt
jj describe -m "second commit"
jj bookmark create main -r @
jj new -m "third: add config"
echo "config = true" > config.txt
jj describe -m "third: add config"
jj new -m "fourth: logging"
echo "log setup" > logging.txt
jj describe -m "fourth: logging"
jj new -m "fifth: error handling"
echo "handle errors" > errors.txt
jj describe -m "fifth: error handling"
jj new -m "wip"

# --- init ji config ---
JI_DIRECTIVE_FILE="$DIRECTIVE" command ji init
cat > .config/ji.toml << 'TOML'
workspace-path = "../../workspaces/{{ repo }}.{{ bookmark }}"
TOML

# --- create workspaces through ji ---
JI_DIRECTIVE_FILE="$DIRECTIVE" command ji new feature/alpha --revision main -m "alpha start"
cd "$DIR/workspaces/eg.feature-alpha"
jj new -m "alpha: add widget"
echo "widget" > widget.txt
jj describe -m "alpha: add widget"
jj new -m "alpha: refine widget"
echo "widget v2" > widget.txt
jj describe -m "alpha: refine widget"
jj new -m "wip"

cd "$REPO"
JI_DIRECTIVE_FILE="$DIRECTIVE" command ji new feature/beta --revision main -m "beta start"
cd "$DIR/workspaces/eg.feature-beta"
jj new -m "beta: scaffolding"
echo "scaffold" > scaffold.txt
jj describe -m "beta: scaffolding"
jj new -m "beta: implement core"
echo "core" > core.txt
jj describe -m "beta: implement core"
jj new -m "beta: tests"
echo "tests" > tests.txt
jj describe -m "beta: tests"
jj new -m "wip"

cd "$REPO"
JI_DIRECTIVE_FILE="$DIRECTIVE" command ji new hotfix/sec-123 --revision main -m "hotfix start"
cd "$DIR/workspaces/eg.hotfix-sec-123"
jj new -m "hotfix: patch security vuln"
echo "patch" > patch.txt
jj describe -m "hotfix: patch security vuln"

cd "$REPO"
JI_DIRECTIVE_FILE="$DIRECTIVE" command ji new scratch --revision main -m "scratch workspace"

cd "$REPO"
JI_DIRECTIVE_FILE="$DIRECTIVE" command ji new feature/deep --revision @ -m "deep start"
cd "$DIR/workspaces/eg.feature-deep"
jj new -m "deep: schema design"
echo "schema v1" > schema.txt
jj describe -m "deep: schema design"
jj new -m "deep: migrations"
echo "migrate" > migrate.txt
jj describe -m "deep: migrations"
jj new -m "deep: seed data"
echo "seeds" > seeds.txt
jj describe -m "deep: seed data"
jj new -m "wip"

cd "$REPO"
JI_DIRECTIVE_FILE="$DIRECTIVE" command ji new experiment/stale --revision @--- -m "stale experiment"

# --- done ---
echo ""
echo "=== Playground ready ==="
echo "  repo:       $REPO"
echo "  workspaces: $DIR/workspaces/"
echo ""
echo "  cd $REPO && ji"
playground_jail_handoff_hint
